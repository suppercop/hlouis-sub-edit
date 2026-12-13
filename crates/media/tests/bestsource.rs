//! `BestSource` provider tests on clips generated at test time with the project's LGPL
//! `ffmpeg.exe` (`.native/tools`, or `HLOUIS_FFMPEG`). No media is committed.

use media::{
    AudioProvider, AudioUpgradeStatus, BestSourceAudio, BestSourceOptions, BestSourceProvider,
    FastOpen, FfmsVideo, HybridOptions, HybridVideo, IndexCache, IndexPhase, IndexStore,
    MediaError, PartialIndex, PlanarFrame, PreindexHandle, ProviderKind, QuickVideo,
    ThreadPriority, UpgradeStatus, VideoProvider, list_video_tracks,
};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

fn ffmpeg() -> Option<PathBuf> {
    tool("ffmpeg", "HLOUIS_FFMPEG")
}

fn tool(name: &str, env_var: &str) -> Option<PathBuf> {
    if let Ok(p) = std::env::var(env_var) {
        return Some(PathBuf::from(p));
    }
    let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
        |_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
        PathBuf::from,
    );
    let exe = native.join("tools").join(format!("{name}.exe"));
    if exe.exists() {
        Some(exe)
    } else {
        assert!(
            std::env::var_os("CI").is_none(),
            "project {name}.exe not found in CI ({})",
            exe.display()
        );
        eprintln!("skipping: {} not found", exe.display());
        None
    }
}

fn work_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hlouis-bs-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Keyframes in display order, from the container's packet flags (ffprobe ground truth).
fn probe_keyframes(path: &Path) -> Vec<usize> {
    let exe = tool("ffprobe", "HLOUIS_FFPROBE").expect("ffprobe");
    let out = Command::new(exe)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["packet=pts,flags", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("spawn ffprobe");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pkts: Vec<(i64, bool)> = text
        .lines()
        .filter_map(|l| {
            let (pts, flags) = l.split_once(',')?;
            Some((pts.trim().parse().ok()?, flags.starts_with('K')))
        })
        .collect();
    pkts.sort_unstable();
    pkts.iter()
        .enumerate()
        .filter_map(|(i, &(_, k))| k.then_some(i))
        .collect()
}

// After dropping both providers a Windows scanner may still hold the fixture.
// Only retry ERROR_SHARING_VIOLATION; a persistent lock still fails the test.
fn rename_when_unlocked(from: &Path, to: &Path) {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let start = std::time::Instant::now();
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return,
            Err(e)
                if cfg!(windows)
                    && e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
                    && start.elapsed() < std::time::Duration::from_secs(1) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => panic!("move source {} -> {}: {e}", from.display(), to.display()),
        }
    }
}

fn run_ffmpeg(args: &[&str]) {
    let exe = ffmpeg().expect("ffmpeg");
    let out = Command::new(exe)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .expect("spawn ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

const CFR_FRAMES: usize = 240;
const GOP: usize = 24;
const AUDIO_SAMPLES: u64 = 48_000 * 5;

/// 320x240 MPEG-4 ASP with B-frames (reordering), fixed GOP 24, at 24000/1001,
/// plus 5 s of 48 kHz stereo FLAC.
fn cfr_clip() -> Option<&'static Path> {
    static CLIP: OnceLock<Option<PathBuf>> = OnceLock::new();
    CLIP.get_or_init(|| {
        ffmpeg()?;
        let out = work_dir().join("cfr.mkv");
        let frames = CFR_FRAMES.to_string();
        let gop = GOP.to_string();
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=24000/1001",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=5",
            "-frames:v",
            &frames,
            "-c:v",
            "mpeg4",
            "-q:v",
            "3",
            "-bf",
            "2",
            "-g",
            &gop,
            "-sc_threshold",
            "1000000000",
            "-ac",
            "2",
            "-c:a",
            "flac",
            out.to_str().expect("utf8 path"),
        ]);
        Some(out)
    })
    .as_deref()
}

const VFR_FRAMES: usize = 96;

fn vfr_expected_ms(i: usize) -> i64 {
    let i = i64::try_from(i).expect("small index");
    if i < 48 { i * 40 } else { 1920 + (i - 48) * 20 }
}

/// 48 frames at 40 ms then 48 frames at 20 ms (true VFR in Matroska, 1 ms timebase).
fn vfr_clip() -> Option<&'static Path> {
    static CLIP: OnceLock<Option<PathBuf>> = OnceLock::new();
    CLIP.get_or_init(|| {
        ffmpeg()?;
        let out = work_dir().join("vfr.mkv");
        let frames = VFR_FRAMES.to_string();
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=50",
            "-vf",
            "settb=1/1000,setpts='if(lt(N,48),N*40,1920+(N-48)*20)'",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "1:1000",
            "-frames:v",
            &frames,
            "-c:v",
            "mpeg4",
            "-q:v",
            "3",
            "-g",
            "12",
            out.to_str().expect("utf8 path"),
        ]);
        Some(out)
    })
    .as_deref()
}

fn no_cache() -> BestSourceOptions {
    BestSourceOptions {
        cache: IndexCache::Disabled,
        ..BestSourceOptions::default()
    }
}

fn open_bs(path: &Path) -> BestSourceProvider {
    let cancel = AtomicBool::new(false);
    BestSourceProvider::open_with_progress(path, &no_cache(), &cancel, |_, _| {})
        .expect("open with BestSource")
}

fn checksum(data: &[u8]) -> u64 {
    // FNV-1a: stable, dependency-free.
    data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[test]
fn bundled_codecs_seek_to_the_same_frames_as_linear_decode() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir();
    for (name, ext, encoder, format, extra) in [
        ("avc", "mkv", "libopenh264", "yuv420p", &[][..]),
        (
            "hevc",
            "mkv",
            "libkvazaar",
            "yuv420p",
            // The pinned Windows encoder's SIMD path crashes on this tiny fixture.
            &["-kvazaar-params", "cpuid=0,threads=1,owf=0,wpp=0"][..],
        ),
        (
            "vp9",
            "webm",
            "libvpx-vp9",
            "yuv420p",
            &["-deadline", "realtime"][..],
        ),
        ("mpeg2", "ts", "mpeg2video", "yuv420p", &["-bf", "2"][..]),
        (
            "av1",
            "mkv",
            "libaom-av1",
            "yuv420p10le",
            &[
                "-cpu-used",
                "8",
                "-c:a",
                "libopus",
                "-mapping_family",
                "1",
                "-color_primaries",
                "bt2020",
                "-color_trc",
                "smpte2084",
                "-colorspace",
                "bt2020nc",
            ][..],
        ),
    ] {
        let path = dir.join(format!("codec-{name}.{ext}"));
        let mut args = vec!["-f", "lavfi", "-i", "testsrc2=size=128x96:rate=25"];
        if name == "av1" {
            args.extend([
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.1*sin(1000*t)|0.1*sin(900*t)|0.1*sin(800*t)|0.1*sin(60*t)|0.1*sin(600*t)|0.1*sin(500*t):s=48000:d=2:c=5.1",
            ]);
        }
        args.extend([
            "-frames:v",
            "48",
            "-c:v",
            encoder,
            "-pix_fmt",
            format,
            "-threads",
            "2",
            "-g",
            "8",
        ]);
        args.extend(extra);
        args.push(path.to_str().expect("utf8 path"));
        run_ffmpeg(&args);

        assert_codec_seek(&path, name, if name == "av1" { 10 } else { 8 });
        if name == "av1" {
            assert_opus_surround(&path);
        }
    }
}

fn assert_codec_seek(path: &Path, name: &str, bits: i32) {
    let mut quick = QuickVideo::open(path, -1, 2).expect("first-frame decoder");
    let mut seq = open_bs(path);
    let mut seek = open_bs(path);
    let mut pixels = Vec::new();
    assert_eq!(seq.info().num_frames, 48, "{name}");
    assert_eq!(seq.planar_format().bits, bits, "{name}");
    let expected: Vec<_> = (0..48)
        .map(|frame| {
            let pts = seq
                .decode_frame_into(frame, &mut pixels)
                .expect("linear frame");
            (pts, checksum(&pixels))
        })
        .collect();
    quick
        .decode_frame_into(0, &mut pixels)
        .expect("quick first frame");
    assert_eq!(checksum(&pixels), expected[0].1, "{name}");
    for frame in [47, 8, 25, 1, 31, 0] {
        let pts = seek
            .decode_frame_into(frame, &mut pixels)
            .expect("random frame");
        assert_eq!(
            (pts, checksum(&pixels)),
            expected[frame],
            "{name} frame {frame}"
        );
    }
}

fn assert_opus_surround(path: &Path) {
    let mut audio =
        BestSourceAudio::open_with_progress(path, &no_cache(), &AtomicBool::new(false), |_, _| {})
            .expect("index Opus from AV1 clip");
    let info = audio.audio_info();
    assert_eq!(
        (info.channels, info.bytes_per_sample, info.is_float),
        (6, 4, true)
    );
    let frame_bytes = info.frame_bytes();
    let mut pcm = Vec::new();
    audio
        .samples_into(24_000, 1024, &mut pcm)
        .expect("seek Opus");
    assert_eq!(pcm.len(), 1024 * frame_bytes);
    for channel in 0..6 {
        assert!(
            pcm.chunks_exact(frame_bytes).any(|frame| {
                let sample = frame[channel * 4..channel * 4 + 4]
                    .try_into()
                    .expect("sample bytes");
                f32::from_le_bytes(sample).abs() > 0.0001
            }),
            "Opus channel {channel} is silent"
        );
    }
}

#[test]
fn opens_generated_clip_with_expected_metadata() {
    let Some(clip) = cfr_clip() else { return };
    let v = open_bs(clip);
    let info = v.info();
    assert_eq!(v.kind(), ProviderKind::BestSource);
    assert_eq!((info.width, info.height), (320, 240));
    assert_eq!(info.num_frames, CFR_FRAMES);
    assert_eq!((info.fps_num, info.fps_den), (24000, 1001));
    assert!(
        (info.duration_ms - 10_010.0).abs() < 2.0,
        "{}",
        info.duration_ms
    );
    let planar = v.planar_format();
    assert_eq!(planar.color_family, 3);
    assert_eq!(planar.bits, 8);
    assert_eq!((planar.sub_sampling_w, planar.sub_sampling_h), (1, 1));
}

#[test]
fn random_seeks_match_sequential_decode() {
    let Some(clip) = cfr_clip() else { return };
    let mut v = open_bs(clip);
    let mut buf = Vec::new();
    let mut seq = Vec::with_capacity(CFR_FRAMES);
    for n in 0..CFR_FRAMES {
        let pts = v.decode_frame_into(n, &mut buf).expect("sequential decode");
        assert_eq!(pts, v.info().frame_pts_ms[n]);
        assert_eq!(buf.len(), 320 * 240 * 4);
        seq.push(checksum(&buf));
    }
    // testsrc2 has a frame counter, so every frame must be distinct.
    let mut uniq = seq.clone();
    uniq.sort_unstable();
    uniq.dedup();
    assert_eq!(uniq.len(), CFR_FRAMES, "decoded frames are not distinct");

    let mut v2 = open_bs(clip);
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut targets = vec![CFR_FRAMES - 1, 0, GOP, GOP - 1, GOP + 1, 5 * GOP + 7];
    for _ in 0..80 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        targets.push(usize::try_from(state % CFR_FRAMES as u64).expect("fits"));
    }
    for n in targets {
        v2.decode_frame_into(n, &mut buf).expect("random decode");
        assert_eq!(checksum(&buf), seq[n], "frame {n} differs after seek");
    }
}

#[test]
fn ffms2_and_bestsource_agree_on_frames_keyframes_and_timestamps() {
    let Some(clip) = cfr_clip() else { return };
    let cancel = AtomicBool::new(false);
    let mut ff = FfmsVideo::open_with_progress(clip, &cancel, |_, _| {}).expect("ffms2 open");
    let mut bs = open_bs(clip);
    let truth = probe_keyframes(clip);
    // Fixed GOP; the encoder may also code the very last frame as an I-frame.
    let gop_kf: Vec<usize> = (0..CFR_FRAMES).step_by(GOP).collect();
    assert!(truth.starts_with(&gop_kf), "{truth:?}");
    assert_eq!(bs.info().keyframes, truth);
    // FFMS2 must agree on the regular GOP keyframes (it may drop a trailing one).
    assert!(ff.info().keyframes.iter().all(|k| truth.contains(k)));
    assert!(ff.info().keyframes.starts_with(&gop_kf));
    assert_eq!(bs.info().frame_pts_ms, ff.info().frame_pts_ms);
    assert_eq!(bs.next_keyframe(0), Some(GOP));
    assert_eq!(bs.prev_keyframe(GOP), Some(0));
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for n in [0, 1, 50, 239] {
        VideoProvider::decode_frame_into(&mut ff, n, &mut a).expect("ffms decode");
        bs.decode_frame_into(n, &mut b).expect("bs decode");
        assert_eq!(a.len(), b.len());
        // Same source pixels; tolerate small YUV->RGB rounding differences between paths.
        let diff: u64 = a
            .iter()
            .zip(&b)
            .map(|(&x, &y)| u64::from(x.abs_diff(y)))
            .sum();
        let mean = diff as f64 / a.len() as f64;
        assert!(mean < 3.0, "frame {n}: mean abs diff {mean}");
    }
}

#[test]
fn vfr_timecodes_are_exact() {
    let Some(clip) = vfr_clip() else { return };
    let v = open_bs(clip);
    let info = v.info();
    assert_eq!(info.num_frames, VFR_FRAMES);
    let first = info.frame_pts_ms[0];
    for (i, &pts) in info.frame_pts_ms.iter().enumerate() {
        assert_eq!(pts - first, vfr_expected_ms(i), "frame {i}");
    }
    assert_eq!(info.keyframes, probe_keyframes(clip));
    assert!(info.keyframes.starts_with(&[0, 12, 24, 36, 48]));
}

#[test]
fn planar_yuv_export() {
    let Some(clip) = cfr_clip() else { return };
    let mut v = open_bs(clip);
    let mut f = PlanarFrame::default();
    v.decode_planar_into(100, &mut f).expect("planar decode");
    assert_eq!(f.strides, [320, 160, 160]);
    assert_eq!(f.planes[0].len(), 320 * 240);
    assert_eq!(f.planes[1].len(), 160 * 120);
    let luma_sum: u64 = f.planes[0].iter().map(|&x| u64::from(x)).sum();
    assert!(luma_sum > 0);
    let mut g = PlanarFrame::default();
    v.decode_planar_into(3, &mut g).expect("planar decode");
    v.decode_planar_into(100, &mut g)
        .expect("planar decode again");
    assert_eq!(f.planes, g.planes);
}

#[test]
fn audio_sample_count_and_reads() {
    let Some(clip) = cfr_clip() else { return };
    let cancel = AtomicBool::new(false);
    let mut a = BestSourceAudio::open_with_progress(clip, &no_cache(), &cancel, |_, _| {})
        .expect("open audio");
    let info = a.audio_info().clone();
    assert_eq!(a.kind(), ProviderKind::BestSource);
    assert_eq!(info.sample_rate, 48_000);
    assert_eq!(info.channels, 2);
    assert_eq!(info.num_samples, AUDIO_SAMPLES);
    let mut first = Vec::new();
    a.samples_into(100_000, 4096, &mut first).expect("read");
    assert_eq!(first.len(), 4096 * info.frame_bytes());
    assert!(first.iter().any(|&x| x != 0), "sine must not be silent");
    let mut again = Vec::new();
    a.samples_into(0, 16, &mut again).expect("read start");
    a.samples_into(100_000, 4096, &mut again).expect("re-read");
    assert_eq!(first, again);
    // Past the end is silence, not an error.
    a.samples_into(AUDIO_SAMPLES - 10, 100, &mut again)
        .expect("read past end");
    assert!(again[10 * info.frame_bytes()..].iter().all(|&x| x == 0));
}

#[test]
fn index_cache_is_written_and_reused() {
    let Some(clip) = cfr_clip() else { return };
    let base = work_dir().join("cfr-index");
    let index = work_dir().join("cfr-index.0.bsindex");
    let _ = std::fs::remove_file(&index);
    let opts = BestSourceOptions {
        cache: IndexCache::File(base),
        ..BestSourceOptions::default()
    };
    let cancel = AtomicBool::new(false);
    let mut calls = 0;
    let first = BestSourceProvider::open_with_progress(clip, &opts, &cancel, |_, _| calls += 1)
        .expect("first open");
    assert!(calls > 0, "indexing reports progress");
    assert!(index.exists(), "index file written");
    let mut calls2 = 0;
    let second = BestSourceProvider::open_with_progress(clip, &opts, &cancel, |_, _| calls2 += 1)
        .expect("cached open");
    assert_eq!(calls2, 0, "cached open does not re-index");
    assert_eq!(first.info().frame_pts_ms, second.info().frame_pts_ms);
    assert_eq!(first.info().keyframes, second.info().keyframes);
}

#[test]
fn indexing_can_be_cancelled() {
    let Some(clip) = cfr_clip() else { return };
    let cancel = AtomicBool::new(false);
    let res = BestSourceProvider::open_with_progress(clip, &no_cache(), &cancel, |_, _| {
        cancel.store(true, Ordering::Relaxed);
    });
    assert!(matches!(res, Err(MediaError::Cancelled)), "{:?}", res.err());
}

#[test]
fn missing_file_is_a_clean_error() {
    let cancel = AtomicBool::new(false);
    let res = BestSourceProvider::open_with_progress(
        Path::new("C:\\definitely\\not\\here.mkv"),
        &no_cache(),
        &cancel,
        |_, _| {},
    );
    match res {
        Err(MediaError::BestSource(msg)) => assert_ne!(msg, ""),
        other => panic!("unexpected: {:?}", other.err()),
    }
}

fn hybrid_opts(fast: FastOpen, store: Option<IndexStore>) -> HybridOptions {
    HybridOptions {
        fast,
        bestsource: no_cache(),
        audio_track: -1,
        index_audio: true,
        store,
        priority: ThreadPriority::BelowNormal,
        ..HybridOptions::default()
    }
}

#[test]
fn hybrid_starts_fast_then_switches_to_bestsource() {
    let Some(clip) = cfr_clip() else { return };
    for fast in [FastOpen::Quick, FastOpen::Ffms2] {
        let cancel = AtomicBool::new(false);
        let mut h = HybridVideo::open(clip, &hybrid_opts(fast, None), &cancel, |_, _| {})
            .expect("hybrid open");
        let mut buf = Vec::new();
        if h.is_indexing() {
            assert!(h.index_progress().is_some());
            h.decode_frame_into(10, &mut buf)
                .expect("decode on fast path");
        }
        match h.wait_upgrade() {
            UpgradeStatus::Switched | UpgradeStatus::Done => {}
            other => panic!("upgrade failed: {other:?}"),
        }
        assert_eq!(h.kind(), ProviderKind::BestSource);
        assert!(h.is_frame_exact());
        assert!(h.index_progress().is_none());
        assert_eq!(h.info().num_frames, CFR_FRAMES);
        h.decode_frame_into(10, &mut buf)
            .expect("decode on bestsource");
    }
}

#[test]
fn hybrid_with_store_opens_exact_directly_the_second_time() {
    let Some(clip) = cfr_clip() else { return };
    let store = IndexStore::new(work_dir().join("store"), IndexStore::DEFAULT_MAX_BYTES);
    let cancel = AtomicBool::new(false);
    let opts = hybrid_opts(FastOpen::Quick, Some(store.clone()));
    let mut h = HybridVideo::open(clip, &opts, &cancel, |_, _| {}).expect("first open");
    assert_eq!(h.kind(), ProviderKind::Quick);
    assert!(!h.is_frame_exact());
    assert!(matches!(h.wait_upgrade(), UpgradeStatus::Switched));
    drop(h);
    assert!(store.has_index(clip));
    let mut h2 = HybridVideo::open(clip, &opts, &cancel, |_, _| {}).expect("cached open");
    assert_eq!(h2.kind(), ProviderKind::BestSource);
    assert!(!h2.is_indexing());
    assert!(h2.index_progress().is_none());
    assert!(matches!(h2.wait_upgrade(), UpgradeStatus::Done));
    assert!(matches!(h2.poll_audio(), AudioUpgradeStatus::Ready));
    let mut aud = h2.take_audio().expect("cached audio attached");
    let mut pcm = Vec::new();
    aud.samples_into(0, 256, &mut pcm)
        .expect("read cached audio samples");
    assert_eq!(pcm.len(), 256 * aud.audio_info().frame_bytes());
}

#[test]
fn quick_open_decodes_frames_matching_exact_decode_on_cfr() {
    let Some(clip) = cfr_clip() else { return };
    let mut q = QuickVideo::open(clip, -1, 0).expect("quick open");
    assert!(!q.is_frame_exact());
    assert_eq!((q.info().width, q.info().height), (320, 240));
    assert!(
        q.info().num_frames.abs_diff(CFR_FRAMES) <= 1,
        "{} frames, {} ms, fps {}/{}",
        q.info().num_frames,
        q.info().duration_ms,
        q.info().fps_num,
        q.info().fps_den
    );
    let mut bs = open_bs(clip);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    // Sequential, forward skip, backward seek and long seek.
    for n in [0, 1, 2, 30, 31, 200, 5, 120, 121, 239] {
        let pts = q.decode_frame_into(n, &mut a).expect("quick decode");
        bs.decode_frame_into(n, &mut b).expect("exact decode");
        assert_eq!(pts, bs.info().frame_pts_ms[n], "frame {n} pts");
        assert_eq!(checksum(&a), checksum(&b), "frame {n} pixels");
    }
}

#[test]
fn track_list_reports_video_and_audio() {
    let Some(clip) = cfr_clip() else { return };
    let types = media::track_types(clip).expect("track list");
    assert_eq!(types, vec![0, 1]);
}

#[test]
fn progressive_exact_seeking_matches_bestsource_and_switches_seamlessly() {
    let Some(cfr) = cfr_clip() else { return };
    let Some(vfr) = vfr_clip() else { return };
    for (clip, check_frame) in [(cfr, 60usize), (vfr, 72usize)] {
        let mut bs_truth = open_bs(clip);
        let mut truth_rgba = Vec::new();
        let truth_pts = bs_truth
            .decode_frame_into(check_frame, &mut truth_rgba)
            .expect("truth decode");

        let partial = PartialIndex::new().expect("partial index");
        let mut q =
            QuickVideo::open_with_partial(clip, -1, 2, Some(partial.clone())).expect("quick");
        assert!(!q.is_frame_exact());
        assert!(!q.is_frame_exact_at(check_frame));

        let cancel = AtomicBool::new(false);
        let saw_partial_exact = std::sync::atomic::AtomicBool::new(false);
        let mut q_rgba = Vec::new();
        let _bs = BestSourceProvider::open_with_partial_and_progress(
            clip,
            &no_cache(),
            Some(&partial),
            &cancel,
            |_cur, _tot| {
                if !saw_partial_exact.load(Ordering::Relaxed) && partial.is_exact_at(check_frame) {
                    assert!(q.is_frame_exact_at(check_frame));
                    let pts = q
                        .decode_frame_into(check_frame, &mut q_rgba)
                        .expect("progressive exact decode");
                    assert_eq!(
                        pts, truth_pts,
                        "progressive PTS mismatch at frame {check_frame}"
                    );
                    assert_eq!(
                        checksum(&q_rgba),
                        checksum(&truth_rgba),
                        "progressive pixel mismatch at frame {check_frame}"
                    );
                    saw_partial_exact.store(true, Ordering::Relaxed);
                }
            },
        )
        .expect("index with partial");
        assert!(saw_partial_exact.load(Ordering::Relaxed));
        assert!(q.is_frame_exact_at(check_frame));
        assert!(q.next_keyframe(0).is_some());
    }
}

#[test]
fn hybrid_video_reports_audio_before_the_exact_upgrade_and_handles_no_audio() {
    let Some(cfr) = cfr_clip() else { return };
    let Some(vfr) = vfr_clip() else { return };
    let store_dir = work_dir().join("audio-first-store");
    let _ = std::fs::remove_dir_all(&store_dir);
    let store = IndexStore::new(store_dir, IndexStore::DEFAULT_MAX_BYTES);
    let cancel = AtomicBool::new(false);
    let mut h = HybridVideo::open(
        cfr,
        &hybrid_opts(FastOpen::Quick, Some(store.clone())),
        &cancel,
        |_, _| {},
    )
    .expect("hybrid open");

    // The first phase shown to the user is the audio index.
    assert_eq!(
        h.index_progress().map(|p| p.phase),
        Some(IndexPhase::Audio),
        "audio progress must be shown first"
    );

    let mut audio_ready = false;
    let mut video_switched = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline && !(audio_ready && video_switched) {
        if !audio_ready {
            match h.poll_audio() {
                AudioUpgradeStatus::Ready => audio_ready = true,
                AudioUpgradeStatus::Failed(e) => panic!("audio upgrade failed: {e}"),
                AudioUpgradeStatus::NoAudio => panic!("expected audio track on cfr clip"),
                AudioUpgradeStatus::Pending => {}
            }
        }
        if !video_switched {
            match h.poll_upgrade() {
                UpgradeStatus::Switched => {
                    video_switched = true;
                    assert_eq!(h.kind(), ProviderKind::BestSource);
                    assert!(h.is_frame_exact());
                    // Audio must be usable by the time video publishes its exact index.
                    assert!(
                        !matches!(h.poll_audio(), AudioUpgradeStatus::Pending),
                        "audio must be ready before the video upgrade"
                    );
                    audio_ready = true;
                }
                UpgradeStatus::Failed(e) => panic!("video upgrade failed: {e}"),
                UpgradeStatus::Pending | UpgradeStatus::Done => {}
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(audio_ready, "audio index must land");
    assert!(video_switched, "video must switch to exact");
    let mut aud = h.take_audio().expect("audio provider ready");
    let mut pcm = Vec::new();
    aud.samples_into(0, 1024, &mut pcm)
        .expect("read audio samples");
    assert_eq!(pcm.len(), 1024 * aud.audio_info().frame_bytes());
    drop(h);

    // Silent VFR clip reports NoAudio cleanly (never an error).
    let mut hv = HybridVideo::open(
        vfr,
        &hybrid_opts(FastOpen::Quick, Some(store)),
        &cancel,
        |_, _| {},
    )
    .expect("open silent vfr");
    assert!(matches!(hv.wait_upgrade(), UpgradeStatus::Switched));
    assert!(matches!(hv.poll_audio(), AudioUpgradeStatus::NoAudio));
}

#[test]
fn corrupt_cache_files_rebuild_safely_and_never_crash() {
    let Some(clip) = cfr_clip() else { return };
    let store_dir = work_dir().join("corrupt-store");
    let _ = std::fs::remove_dir_all(&store_dir);
    let store = IndexStore::new(store_dir, IndexStore::DEFAULT_MAX_BYTES);
    let cancel = AtomicBool::new(false);

    // First build valid video + audio cache entries.
    let mut h = HybridVideo::open(
        clip,
        &hybrid_opts(FastOpen::Quick, Some(store.clone())),
        &cancel,
        |_, _| {},
    )
    .expect("initial open");
    assert!(matches!(h.wait_upgrade(), UpgradeStatus::Switched));
    drop(h);

    let entries = store.entries_for(clip).expect("entries");
    assert_ne!(entries.len(), 0);

    // Corrupt every .bsindex with 0 bytes, truncated bytes, and random garbage.
    for payload in [Vec::new(), b"BS2V\x00\x00".to_vec(), vec![0xDEu8; 256]] {
        for p in &entries {
            std::fs::write(p, &payload).expect("write corrupt cache");
        }
        // BestSourceProvider direct open rebuilds cleanly.
        let opts = BestSourceOptions {
            cache: store.cache_for(clip).expect("cache"),
            ..BestSourceOptions::default()
        };
        let bs = BestSourceProvider::open_with_progress(clip, &opts, &cancel, |_, _| {})
            .expect("rebuild from corrupt cache");
        assert_eq!(bs.info().num_frames, CFR_FRAMES);
        drop(bs);

        // Corrupt again and test HybridVideo: must NOT hang or crash, opens Quick first and rebuilds!
        for p in &entries {
            std::fs::write(p, &payload).expect("write corrupt cache");
        }
        let mut h2 = HybridVideo::open(
            clip,
            &hybrid_opts(FastOpen::Quick, Some(store.clone())),
            &cancel,
            |_, _| {},
        )
        .expect("hybrid open with corrupt cache");
        assert_eq!(h2.kind(), ProviderKind::Quick);
        assert!(matches!(h2.wait_upgrade(), UpgradeStatus::Switched));
        assert_eq!(h2.kind(), ProviderKind::BestSource);
        assert!(matches!(h2.poll_audio(), AudioUpgradeStatus::Ready));
    }
}

#[test]
fn sibling_preindexer_pauses_resumes_and_respects_cache_cap() {
    let Some(clip) = cfr_clip() else { return };
    let dir = work_dir().join("siblings");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ep1 = dir.join("ep01.mkv");
    let ep2 = dir.join("ep02.mkv");
    let ep3 = dir.join("ep03.mkv");
    std::fs::copy(clip, &ep1).unwrap();
    std::fs::copy(clip, &ep2).unwrap();
    std::fs::copy(clip, &ep3).unwrap();
    // Content-keyed cache intentionally shares identical files across copies/mtime changes.
    // Append a tiny valid Matroska Void element to ep2/ep3 so each fixture has distinct bytes.
    for (clip, pad) in [
        (&ep2, &[0xECu8, 0x81, 0x01][..]),
        (&ep3, &[0xECu8, 0x82, 0x02, 0x02][..]),
    ] {
        std::fs::File::options()
            .append(true)
            .open(clip)
            .unwrap()
            .write_all(pad)
            .unwrap();
    }
    std::fs::write(dir.join("readme.txt"), b"ignore me").unwrap();

    let store = IndexStore::new(
        work_dir().join("sibling-store"),
        IndexStore::DEFAULT_MAX_BYTES,
    );
    let cancel = AtomicBool::new(false);
    // Index ep1 first as the currently open video.
    let mut h1 = HybridVideo::open(
        &ep1,
        &hybrid_opts(FastOpen::Quick, Some(store.clone())),
        &cancel,
        |_, _| {},
    )
    .expect("open ep1");
    h1.wait_upgrade();
    drop(h1);
    assert!(store.has_index(&ep1));
    assert!(!store.has_index(&ep2));

    // Start pre-indexer initially paused, ensure it stays paused, then unpause to finish.
    let pre = PreindexHandle::start(&ep1, store.clone(), 2, true).expect("start preindexer");
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert!(pre.snapshot().paused);
    assert!(!pre.is_finished());

    pre.set_paused(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !pre.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(pre.is_finished());
    drop(pre);
    assert!(store.has_index(&ep2));
    assert!(store.has_index(&ep3));

    // Sibling preindex publishes video only. Instant open streams audio separately.
    assert_eq!(store.entries_for(&ep2).expect("ep2 cache").len(), 1);
    assert_eq!(store.entries_for(&ep3).expect("ep3 cache").len(), 1);
    let warm_opts = HybridOptions {
        instant_open: true,
        index_audio: false,
        ..hybrid_opts(FastOpen::Quick, Some(store.clone()))
    };
    let h2 = HybridVideo::open(&ep2, &warm_opts, &cancel, |_, _| {}).expect("open preindexed ep2");
    assert_eq!(h2.kind(), ProviderKind::BestSource);
    assert!(!h2.is_indexing());
    drop(h2);

    // Tight cache cap: keep ep1 protected and respect total_bytes <= cap.
    let ep1_bytes: u64 = store
        .entries_for(&ep1)
        .unwrap()
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len()))
        .sum();
    let mut tight_store = store.clone();
    tight_store.set_max_bytes(ep1_bytes + 512);
    let _ = tight_store.enforce_limit_preserving(Some(&ep1));
    assert!(tight_store.has_index(&ep1));
    assert!(tight_store.total_bytes().unwrap() <= ep1_bytes + 512);
}

#[test]
fn bestsource_error_paths_fall_back_with_visible_message() {
    let dir = work_dir().join("fallback");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Unopenable invalid file returns descriptive error (never silent).
    let garbage = dir.join("not_a_video.mkv");
    std::fs::write(&garbage, b"this is not valid media").unwrap();
    let cancel = AtomicBool::new(false);
    let Err(err) = HybridVideo::open(
        &garbage,
        &hybrid_opts(FastOpen::Quick, None),
        &cancel,
        |_, _| {},
    ) else {
        panic!("garbage file must error");
    };
    assert_ne!(err.to_string(), "");

    // 2. Broken audio track in a valid video container surfaces AudioUpgradeStatus::Failed visibly.
    let Some(cfr) = cfr_clip() else { return };
    let mut bad_audio_opts = hybrid_opts(FastOpen::Quick, None);
    bad_audio_opts.audio_track = 999; // invalid explicit stream index
    let mut h = HybridVideo::open(cfr, &bad_audio_opts, &cancel, |_, _| {})
        .expect("open with bad audio track");
    assert!(matches!(h.wait_upgrade(), UpgradeStatus::Switched));
    match h.poll_audio() {
        AudioUpgradeStatus::Failed(e) => assert_ne!(e.to_string(), ""),
        other => panic!("expected visible audio failure, got {other:?}"),
    }

    // 3. Invalid video track: QuickVideo fails -> falls back to FFMS2 with visible notice,
    // and background BestSource failure surfaces UpgradeStatus::Failed while staying on FFMS2.
    let mut bad_track_opts = hybrid_opts(FastOpen::Quick, None);
    bad_track_opts.bestsource.track = 999;
    let mut h_ff = HybridVideo::open(cfr, &bad_track_opts, &cancel, |_, _| {})
        .expect("fallback to FFMS2 when quick track fails");
    assert_eq!(h_ff.kind(), ProviderKind::Ffms2);
    assert!(
        h_ff.take_fallback_notice().is_some(),
        "fallback to FFMS2 must emit visible notice"
    );
    match h_ff.wait_upgrade() {
        UpgradeStatus::Failed(e) => assert_ne!(e.to_string(), ""),
        other => panic!("expected visible BestSource track failure, got {other:?}"),
    }
    assert_eq!(h_ff.kind(), ProviderKind::Ffms2);

    // 4. Quick succeeds while BestSource fails (unwritable fatal cache file path): stays on
    // QuickVideo with visible UpgradeStatus::Failed message and continues decoding frames.
    let mut unwritable_opts = hybrid_opts(FastOpen::Quick, None);
    unwritable_opts.bestsource.cache = IndexCache::File(cfr.join("impossible_subdir"));
    let mut h_q = HybridVideo::open(cfr, &unwritable_opts, &cancel, |_, _| {})
        .expect("open quick before bestsource cache write failure");
    assert_eq!(h_q.kind(), ProviderKind::Quick);
    match h_q.wait_upgrade() {
        UpgradeStatus::Failed(e) => assert_ne!(e.to_string(), ""),
        other => panic!("expected visible BestSource failure, got {other:?}"),
    }
    assert_eq!(h_q.kind(), ProviderKind::Quick);
    let mut buf = Vec::new();
    h_q.decode_frame_into(0, &mut buf)
        .expect("quick still decodes after fallback");
    assert_ne!(buf.len(), 0);

    // 5. open_cached_only on missing cache fails cleanly.
    let copy = dir.join("ep_disappears.mkv");
    std::fs::copy(cfr, &copy).unwrap();
    let miss = BestSourceProvider::open_cached_only(&copy, &no_cache());
    assert!(matches!(miss, Err(MediaError::BestSource(_))));
}

#[test]
fn instant_video_uses_packet_timing_and_reuses_verified_index_after_rename() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("instant-open");
    std::fs::create_dir_all(&dir).expect("fixture directory");
    let clip = dir.join("before.mkv");
    let renamed = dir.join("after.mkv");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x120:rate=25:duration=4",
        "-itsoffset",
        "0.125",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=880:sample_rate=48000:duration=3",
        "-c:v",
        "libopenh264",
        "-g",
        "25",
        "-c:a",
        "flac",
        clip.to_str().expect("fixture path"),
    ]);
    let mut audio = media::StreamingAudio::open(&clip).expect("stream audio directly");
    let mut pcm = Vec::new();
    let silence = 6_000 * audio.info().frame_bytes();
    assert_eq!(
        audio.read(12_000, &mut pcm).expect("first audio block"),
        12_000
    );
    assert!(pcm[..silence].iter().all(|&sample| sample == 0));
    assert!(pcm[silence..].iter().any(|&sample| sample != 0));

    let opts = HybridOptions {
        instant_open: true,
        index_audio: false,
        store: Some(IndexStore::new(dir.join("indices"), 1024 * 1024)),
        ..HybridOptions::default()
    };
    let cancel = AtomicBool::new(false);
    let mut video = HybridVideo::open(&clip, &opts, &cancel, |_, _| {}).expect("quick video");
    assert_eq!(video.kind(), ProviderKind::Quick);
    video.decode_frame_into(0, &mut pcm).expect("first frame");
    assert!(video.is_frame_exact_at(0));
    video
        .decode_frame_into(1, &mut pcm)
        .expect("sequential frame");
    assert!(video.is_frame_exact_at(1));
    let start = std::time::Instant::now();
    while !video.poll_packet_map().expect("packet index") {
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(video.kind(), ProviderKind::Quick);
    assert!(video.is_frame_exact());
    assert_eq!(video.info().num_frames, 100);
    assert_eq!(video.info().keyframes, [0, 25, 50, 75]);
    let packets = video.time_map().expect("packet time map").clone();
    assert_eq!(packets.pts_ns[90], 3_600_000_000);
    assert_eq!(
        video.decode_frame_into(90, &mut pcm).expect("packet seek"),
        3_600
    );
    assert!(video.is_frame_exact_at(90));
    assert!(matches!(video.wait_upgrade(), UpgradeStatus::Switched));
    assert!(packets.agrees_with(video.time_map().expect("verified time map")));
    drop(video);
    drop(audio);
    rename_when_unlocked(&clip, &renamed);
    let reopened = HybridVideo::open(&renamed, &opts, &cancel, |_, _| {}).expect("cache reopen");
    assert_eq!(reopened.kind(), ProviderKind::BestSource);
    assert!(!reopened.is_indexing());
}

#[test]
fn instant_transport_stream_keeps_distant_preview_approximate() {
    if ffmpeg().is_none() {
        return;
    }
    let clip = work_dir().join("instant-risky.ts");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x120:rate=25:duration=4",
        "-c:v",
        "mpeg2video",
        "-g",
        "12",
        "-f",
        "mpegts",
        clip.to_str().expect("fixture path"),
    ]);
    let cancel = AtomicBool::new(false);
    let opts = HybridOptions {
        instant_open: true,
        index_audio: false,
        bestsource: no_cache(),
        store: None,
        ..HybridOptions::default()
    };
    let mut video = HybridVideo::open(&clip, &opts, &cancel, |_, _| {}).expect("TS open");
    let mut pixels = Vec::new();
    video
        .decode_frame_into(0, &mut pixels)
        .expect("first frame");
    assert!(video.decoded_frame_exact(0));
    video
        .decode_frame_into(75, &mut pixels)
        .expect("keyframe preview");
    assert!(!video.decoded_frame_exact(75));
    assert!(matches!(video.wait_upgrade(), UpgradeStatus::Switched));
    assert!(!video.poll_packet_map().expect("TS packet scan"));
    video
        .decode_frame_into(75, &mut pixels)
        .expect("verified seek");
    assert!(video.decoded_frame_exact(75));
}

#[test]
fn eac3_downmix_metadata_is_extracted_by_streaming_and_bestsource() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("eac3-downmix");
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let path = dir.join("eac3_51_dm.mkv");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=1",
        "-af",
        "pan=5.1(side)|c0=c0|c1=c0|c2=c0|c3=0.5*c0|c4=0.7*c0|c5=0.4*c0",
        "-c:a",
        "eac3",
        "-center_mixlev",
        "0.5946035",
        "-surround_mixlev",
        "0.5000000",
        path.to_str().expect("fixture path"),
    ]);

    let stream = media::StreamingAudio::open(&path).expect("stream eac3");
    let dm = stream
        .info()
        .downmix_info
        .expect("streaming eac3 AV_FRAME_DATA_DOWNMIX_INFO");
    assert!((dm.center_mix_level - 0.5946).abs() < 0.02, "{dm:?}");
    assert!((dm.surround_mix_level - 0.50).abs() < 0.02, "{dm:?}");
    assert!(dm.lfe_mix_level.abs() < 0.01, "{dm:?}");

    let cancel = AtomicBool::new(false);
    let bs = BestSourceAudio::open_with_progress(&path, &no_cache(), &cancel, |_, _| {})
        .expect("bestsource eac3");
    let bs_dm = bs
        .audio_info()
        .downmix_info
        .expect("bestsource eac3 AV_FRAME_DATA_DOWNMIX_INFO");
    assert!((bs_dm.center_mix_level - dm.center_mix_level).abs() < 0.01);
    assert!((bs_dm.surround_mix_level - dm.surround_mix_level).abs() < 0.01);
}

#[test]
fn h264_long_gop_seeks_at_frame_43_and_136_match_sequential() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("h264-gop48-seek");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let path = dir.join("gop48.mkv");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x120:rate=24",
        "-frames:v",
        "160",
        "-c:v",
        "libopenh264",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "48",
        path.to_str().expect("fixture path"),
    ]);

    let cache_dir = dir.join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let opts = BestSourceOptions {
        cache: IndexCache::Dir(cache_dir),
        ..BestSourceOptions::default()
    };

    let mut seq =
        BestSourceProvider::open_with_progress(&path, &opts, &AtomicBool::new(false), |_, _| {})
            .expect("initial open");
    assert_eq!(seq.info().num_frames, 160);
    assert_eq!(seq.info().keyframes, [0, 48, 96, 144]);

    let mut rgba = Vec::new();
    let mut ref_frames = Vec::with_capacity(160);
    for frame in 0..160 {
        let pts = seq
            .decode_frame_into(frame, &mut rgba)
            .expect("sequential frame");
        ref_frames.push((pts, checksum(&rgba)));
    }
    drop(seq);

    let mut seek = BestSourceProvider::open_cached_only(&path, &opts).expect("open cached");
    assert_eq!(seek.info().keyframes, [0, 48, 96, 144]);
    for &target in &[150, 43, 136, 0, 96, 43, 136] {
        let pts = seek
            .decode_frame_into(target, &mut rgba)
            .expect("software seek frame");
        assert_eq!(
            (pts, checksum(&rgba)),
            ref_frames[target],
            "sw frame {target}"
        );
    }

    // Exercise D3D11VA cold-GOP seeks below frame 100 (frame 43 -> gop 0, frame 136 -> gop 96)
    // whenever a Windows GPU D3D11VA adapter is present on the test machine.
    if let Ok(display) = seek.decode_d3d11(0) {
        assert_eq!(display.pts_ms, ref_frames[0].0);
        for &target in &[150, 43, 136, 44, 137, 43, 136] {
            let display = seek.decode_d3d11(target).expect("D3D11VA seek frame");
            assert_eq!(
                (display.width, display.height, display.pts_ms),
                (160, 120, ref_frames[target].0),
                "d3d11 frame {target}"
            );
        }
    }
}

fn assert_quick_yuv_frame0(
    dir: &Path,
    name: &str,
    encoder: &str,
    extra: &[&str],
    expected_depth: u32,
) {
    let path = dir.join(format!("{name}.mkv"));
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x120:rate=24",
        "-frames:v",
        "8",
        "-c:v",
        encoder,
        "-enc_time_base",
        "1:1000",
    ];
    args.extend_from_slice(extra);
    args.push(path.to_str().expect("utf8 path"));
    run_ffmpeg(&args);

    let mut bs = open_bs(&path);
    let map = bs.time_map().expect("bs time_map").clone();
    let raw_pts = bs.info().frame_pts_ms.clone();
    let mut planar = PlanarFrame::default();
    bs.decode_planar_into(0, &mut planar)
        .expect("bs planar frame 0");

    let mut quick = QuickVideo::open(&path, -1, 0).expect("quick open");
    assert!(
        quick
            .apply_packet_map(map, &raw_pts, (1, 1000))
            .expect("apply packet map")
    );

    {
        let display = quick
            .decode_d3d11(0)
            .expect("frame 0 d3d11 fast path")
            .expect("frame 0 display pack present without D3D11VA reopen");
        assert_eq!(display.depth, expected_depth, "{name} bit depth");
        assert_eq!((display.width, display.height), (160, 120));
        assert_eq!(display.pts_ms, raw_pts[0]);

        let (mut y_packed, mut uv_packed) = (Vec::new(), Vec::new());
        display.planes[0].copy_packed_to(&mut y_packed);
        display.planes[1].copy_packed_to(&mut uv_packed);

        if expected_depth == 8 {
            assert_eq!(y_packed, planar.planes[0], "{name} NV12 Y plane parity");
            assert_eq!(uv_packed.len(), planar.planes[1].len() * 2);
            for (i, (&u, &v)) in planar.planes[1]
                .iter()
                .zip(planar.planes[2].iter())
                .enumerate()
            {
                assert_eq!(uv_packed[2 * i], u, "{name} NV12 U[{i}]");
                assert_eq!(uv_packed[2 * i + 1], v, "{name} NV12 V[{i}]");
            }
        } else {
            assert_eq!(y_packed.len(), planar.planes[0].len());
            for (i, (packed_bytes, ref_bytes)) in y_packed
                .as_chunks::<2>()
                .0
                .iter()
                .zip(planar.planes[0].as_chunks::<2>().0.iter())
                .enumerate()
            {
                let got = u16::from_le_bytes(*packed_bytes);
                let expected = (u16::from_le_bytes(*ref_bytes) & 0x3FF) << 6;
                assert_eq!(got, expected, "{name} P010 Y[{i}]");
            }
            assert_eq!(uv_packed.len(), planar.planes[1].len() * 2);
            let u_ref = planar.planes[1].as_chunks::<2>().0;
            let v_ref = planar.planes[2].as_chunks::<2>().0;
            let uv_got = uv_packed.as_chunks::<2>().0;
            for (i, (&u_b, &v_b)) in u_ref.iter().zip(v_ref.iter()).enumerate() {
                let got_u = u16::from_le_bytes(uv_got[2 * i]);
                let got_v = u16::from_le_bytes(uv_got[2 * i + 1]);
                assert_eq!(
                    got_u,
                    (u16::from_le_bytes(u_b) & 0x3FF) << 6,
                    "{name} P010 U[{i}]"
                );
                assert_eq!(
                    got_v,
                    (u16::from_le_bytes(v_b) & 0x3FF) << 6,
                    "{name} P010 V[{i}]"
                );
            }
        }
    }

    // When hardware D3D11VA is available, stepping past frame 0 must cleanly transition
    // into the hardware Display decoder without resetting or failing.
    if let Ok(Some(f1)) = quick.decode_d3d11(1) {
        assert_eq!((f1.width, f1.height, f1.pts_ms), (160, 120, raw_pts[1]));
    }
}

#[test]
fn quick_video_frame_zero_yuv_pack_matches_planar_nv12_and_p010() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("quick-frame0-yuv");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");

    for &(name, encoder, extra, expected_depth) in &[
        (
            "nv12",
            "libopenh264",
            &["-pix_fmt", "yuv420p", "-g", "6"][..],
            8,
        ),
        (
            "p010",
            "libaom-av1",
            &["-cpu-used", "8", "-pix_fmt", "yuv420p10le", "-g", "4"][..],
            10,
        ),
    ] {
        assert_quick_yuv_frame0(&dir, name, encoder, extra, expected_depth);
    }
}

#[test]
fn open_cached_only_eager_d3d11_interoperates_with_sw_fallback() {
    let Some(clip) = cfr_clip() else { return };
    let cache_dir = work_dir().join("cached-eager-d3d11");
    let _ = std::fs::remove_dir_all(&cache_dir);
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let opts = BestSourceOptions {
        cache: IndexCache::Dir(cache_dir),
        ..BestSourceOptions::default()
    };

    let bs =
        BestSourceProvider::open_with_progress(clip, &opts, &AtomicBool::new(false), |_, _| {})
            .expect("seed index cache");
    drop(bs);

    let mut cached = BestSourceProvider::open_cached_only(clip, &opts).expect("open cached");
    let expected_pts = cached.info().frame_pts_ms.clone();
    let mut sw0 = Vec::new();
    let mut sw1 = Vec::new();
    let p0 = cached.decode_frame_into(0, &mut sw0).expect("sw frame 0");
    assert_eq!(p0, expected_pts[0]);

    let has_d3d11 = if let Ok(d0) = cached.decode_d3d11(0) {
        assert_eq!(
            (d0.width, d0.height, d0.pts_ms),
            (320, 240, expected_pts[0])
        );
        true
    } else {
        false
    };
    if has_d3d11 {
        // Switching back to software decode and then returning to D3D11VA must keep parity.
        let p1 = cached.decode_frame_into(1, &mut sw1).expect("sw frame 1");
        assert_eq!(p1, expected_pts[1]);
        let d2 = cached.decode_d3d11(2).expect("d3d11 resume frame 2");
        assert_eq!(
            (d2.width, d2.height, d2.pts_ms),
            (320, 240, expected_pts[2])
        );
    }
}

fn probe_sorted_packet_pts_ms(path: &Path) -> Vec<i64> {
    let exe = tool("ffprobe", "HLOUIS_FFPROBE").expect("ffprobe");
    let out = Command::new(exe)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["packet=pts_time", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("spawn ffprobe");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pts_ms: Vec<i64> = text
        .lines()
        .filter_map(|line| {
            let secs: f64 = line.trim().parse().ok()?;
            #[allow(clippy::cast_possible_truncation)]
            Some((secs * 1_000.0).round() as i64)
        })
        .collect();
    pts_ms.sort_unstable();
    pts_ms
}

fn interleaved_bytes_to_f32(raw: &[u8], info: &media::AudioInfo) -> Vec<f32> {
    if info.is_float && info.bytes_per_sample == 4 {
        raw.as_chunks::<4>()
            .0
            .iter()
            .map(|&c| f32::from_le_bytes(c))
            .collect()
    } else if !info.is_float && info.bytes_per_sample == 2 {
        raw.as_chunks::<2>()
            .0
            .iter()
            .map(|&c| f32::from(i16::from_le_bytes(c)) / 32_768.0)
            .collect()
    } else {
        panic!(
            "unsupported test audio sample format: float={} bps={}",
            info.is_float, info.bytes_per_sample
        );
    }
}

fn best_alignment_and_corr(
    reference: &[f32],
    target_sample: usize,
    clip: &[f32],
    channels: usize,
) -> (isize, f64) {
    let probe_frames = clip.len() / channels;
    let max_lag = 256isize;
    let mut best_lag = 0isize;
    let mut best_corr = f64::NEG_INFINITY;
    for lag in -max_lag..=max_lag {
        let Some(ref_start) = target_sample.checked_add_signed(lag) else {
            continue;
        };
        if ref_start + probe_frames > reference.len() / channels {
            continue;
        }
        let ref_slice = &reference[ref_start * channels..(ref_start + probe_frames) * channels];
        let mut dot = 0.0f64;
        let mut norm_a = 0.0f64;
        let mut norm_b = 0.0f64;
        for (&a, &b) in ref_slice.iter().zip(clip.iter()) {
            let af = f64::from(a);
            let bf = f64::from(b);
            dot += af * bf;
            norm_a += af * af;
            norm_b += bf * bf;
        }
        let denom = (norm_a * norm_b).sqrt();
        if denom > 1e-9 {
            let corr = dot / denom;
            if corr > best_corr {
                best_corr = corr;
                best_lag = lag;
            }
        }
    }
    (best_lag, best_corr)
}

fn assert_multitrack_packet_scan(dir: &Path, name: &str, extra_args: &[&str]) {
    let clip = dir.join(name);
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=30:duration=6",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=6",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=660:sample_rate=48000:duration=6",
    ];
    args.extend_from_slice(extra_args);
    args.push(clip.to_str().expect("clip path"));
    run_ffmpeg(&args);

    let expected_kf = probe_keyframes(&clip);
    let expected_pts_ms = probe_sorted_packet_pts_ms(&clip);
    assert_eq!(expected_pts_ms.len(), 180, "{name} ffprobe frame count");
    assert_eq!(
        expected_kf,
        [0, 30, 60, 90, 120, 150],
        "{name} ffprobe keyframes"
    );

    let store = IndexStore::new(dir.join(format!("idx-{name}")), 8 * 1024 * 1024);
    let opts = HybridOptions {
        fast: FastOpen::Quick,
        instant_open: true,
        index_audio: false,
        store: Some(store),
        ..HybridOptions::default()
    };
    let cancel = AtomicBool::new(false);
    let mut hybrid =
        HybridVideo::open(&clip, &opts, &cancel, |_, _| {}).expect("quick open multitrack");
    let start = std::time::Instant::now();
    while !hybrid.poll_packet_map().expect("poll packet scan") {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(15),
            "{name} packet scan timeout"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    assert!(hybrid.is_frame_exact(), "{name} exact after scan");
    assert_eq!(hybrid.info().num_frames, 180, "{name} scanned frame count");
    assert_eq!(hybrid.info().keyframes, expected_kf, "{name} keyframes");

    let scanned = hybrid.time_map().expect("scanned time map").clone();
    assert_eq!(scanned.pts_ns.len(), expected_pts_ms.len());
    for (idx, (&pts_ns, &ref_ms)) in scanned
        .pts_ns
        .iter()
        .zip(expected_pts_ms.iter())
        .enumerate()
    {
        let got_ms = (pts_ns + 500_000) / 1_000_000;
        assert!(
            (got_ms - ref_ms).abs() <= 1,
            "{name} frame {idx}: scanned={got_ms} ms vs ffprobe={ref_ms} ms"
        );
    }

    assert!(matches!(hybrid.wait_upgrade(), UpgradeStatus::Switched));
    assert!(
        scanned.agrees_with(hybrid.time_map().expect("verified time map")),
        "{name} scan vs verified time map agreement"
    );
}

#[test]
fn packet_scan_discards_non_video_streams_and_matches_ffprobe_on_multitrack_mkv_and_mp4() {
    if ffmpeg().is_none() || tool("ffprobe", "HLOUIS_FFPROBE").is_none() {
        return;
    }
    let dir = work_dir().join("packet-scan-multitrack");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");

    for (name, extra_args) in [
        (
            "multitrack.mkv",
            &[
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-c:v",
                "libopenh264",
                "-g",
                "30",
                "-c:a:0",
                "flac",
                "-c:a:1",
                "aac",
            ][..],
        ),
        (
            "multitrack.mp4",
            &[
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "libopenh264",
                "-g",
                "30",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
            ][..],
        ),
    ] {
        assert_multitrack_packet_scan(&dir, name, extra_args);
    }
}

fn build_long_gop_ref(
    dir: &Path,
    name: &str,
    codec_args: &[&str],
) -> (PathBuf, media::AudioInfo, Vec<f32>) {
    let clip = dir.join(name);
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x120:rate=24:duration=12",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=12",
        "-c:v",
        "libopenh264",
        "-g",
        "240",
    ];
    args.extend_from_slice(codec_args);
    args.push(clip.to_str().expect("fixture path"));
    run_ffmpeg(&args);

    let mut seq = media::StreamingAudio::open(&clip).expect("open sequential reference");
    let info = seq.info().clone();
    let ch = info.channels as usize;
    let total_frames = usize::try_from(info.num_samples).expect("sample count fits");
    let mut raw_ref = Vec::new();
    let mut ref_pcm = Vec::with_capacity(total_frames * ch);
    while ref_pcm.len() / ch < total_frames {
        let want = (total_frames - ref_pcm.len() / ch).min(16_384);
        let got = seq.read(want, &mut raw_ref).expect("read sequential chunk");
        if got == 0 {
            break;
        }
        ref_pcm.extend(interleaved_bytes_to_f32(&raw_ref, &info));
    }
    assert!(ref_pcm.len() / ch >= 11 * 48_000, "{name} decoded duration");
    (clip, info, ref_pcm)
}

fn assert_long_gop_streaming_seeks(dir: &Path, name: &str, codec_args: &[&str]) {
    let (clip, info, ref_pcm) = build_long_gop_ref(dir, name, codec_args);
    let ch = info.channels as usize;
    let mut seek_stream = media::StreamingAudio::open(&clip).expect("open seekable stream");
    let mut raw_probe = Vec::new();
    assert_eq!(
        seek_stream
            .read(24_000, &mut raw_probe)
            .expect("initial 0.5s"),
        24_000
    );

    // 1. Exact no-op seek at cur_sample == 24_000 must stay bit-exact with sequential PCM.
    seek_stream.seek(24_000).expect("noop seek");
    assert_eq!(
        seek_stream.read(4_800, &mut raw_probe).expect("post-noop"),
        4_800
    );
    let probe_noop = interleaved_bytes_to_f32(&raw_probe, &info);
    assert_eq!(
        probe_noop,
        &ref_pcm[24_000 * ch..28_800 * ch],
        "{name} noop seek drifted from sequential position"
    );

    // 2. Short forward skip (+125 ms <= 250 ms) consumes exact sequential samples without flush.
    let forward_target = 28_800 + 6_000;
    seek_stream
        .seek(forward_target as u64)
        .expect("short forward skip");
    assert_eq!(
        seek_stream.read(4_800, &mut raw_probe).expect("post-skip"),
        4_800
    );
    let probe_skip = interleaved_bytes_to_f32(&raw_probe, &info);
    assert_eq!(
        probe_skip,
        &ref_pcm[forward_target * ch..(forward_target + 4_800) * ch],
        "{name} forward skip drifted from sequential position"
    );

    // 3. Mid-GOP backward & forward seeks (deep inside 0..10 s video GOP!) stay sample-accurate.
    for &target in &[73_440usize, 219_216, 474_048, 15_408] {
        seek_stream.seek(target as u64).expect("cold mid-GOP seek");
        assert_eq!(
            seek_stream
                .read(4_800, &mut raw_probe)
                .expect("read seek window"),
            4_800
        );
        let probe = interleaved_bytes_to_f32(&raw_probe, &info);
        let (lag, corr) = best_alignment_and_corr(&ref_pcm, target, &probe, ch);
        assert!(
            lag.abs() <= 48 && corr > 0.999,
            "{name} seek({target}) misaligned: lag={lag} samples, corr={corr:.6}"
        );
    }

    // 4. Past-EOF seek returns 0 samples cleanly, and a subsequent backward seek recovers cleanly.
    seek_stream
        .seek(info.num_samples + 48_000)
        .expect("past-EOF seek");
    assert_eq!(
        seek_stream.read(4_800, &mut raw_probe).expect("EOF read"),
        0
    );
    seek_stream.seek(120_000).expect("recover from EOF");
    assert_eq!(
        seek_stream
            .read(4_800, &mut raw_probe)
            .expect("post-EOF read"),
        4_800
    );
    let recovered = interleaved_bytes_to_f32(&raw_probe, &info);
    let (lag, corr) = best_alignment_and_corr(&ref_pcm, 120_000, &recovered, ch);
    assert!(
        lag.abs() <= 48 && corr > 0.999,
        "{name} recovery seek misaligned: lag={lag}, corr={corr:.6}"
    );
}

#[test]
fn streaming_audio_long_gop_mkv_and_mp4_aac_opus_seeks_match_sequential_and_fast_paths() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("stream-seek-fastpaths");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");

    for (name, codec_args) in [
        ("longgop-opus.mkv", &["-c:a", "libopus", "-b:a", "96k"][..]),
        ("longgop-aac.mp4", &["-c:a", "aac", "-b:a", "128k"][..]),
    ] {
        assert_long_gop_streaming_seeks(&dir, name, codec_args);
    }
}

#[test]
fn cached_reopen_mp4_header_fast_path_preserves_video_and_audio_parity() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("cached-mp4-fast-probe");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let clip = dir.join("clip.mp4");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x120:rate=30:duration=4",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=523:sample_rate=48000:duration=4",
        "-c:v",
        "libopenh264",
        "-g",
        "30",
        "-c:a",
        "aac",
        clip.to_str().expect("fixture path"),
    ]);

    let store = IndexStore::new(dir.join("indices"), 8 * 1024 * 1024);
    let opts = HybridOptions {
        fast: FastOpen::Quick,
        instant_open: true,
        index_audio: true,
        store: Some(store.clone()),
        ..HybridOptions::default()
    };
    let cancel = AtomicBool::new(false);
    let mut hybrid = HybridVideo::open(&clip, &opts, &cancel, |_, _| {}).expect("seed mp4 cache");
    assert!(matches!(hybrid.wait_upgrade(), UpgradeStatus::Switched));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !matches!(hybrid.poll_audio(), AudioUpgradeStatus::Ready) {
        assert!(
            std::time::Instant::now() < deadline,
            "mp4 audio index timeout"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let expected_num_frames = hybrid.info().num_frames;
    let expected_keyframes = hybrid.info().keyframes.clone();
    let mut expected_rgba = Vec::new();
    let expected_pts = hybrid
        .decode_frame_into(75, &mut expected_rgba)
        .expect("ref frame 75");
    let expected_samples = hybrid
        .audio()
        .expect("audio provider")
        .audio_info()
        .num_samples;
    drop(hybrid);

    let bs_opts = BestSourceOptions {
        cache: store.cache_for(&clip).expect("video cache path"),
        ..BestSourceOptions::default()
    };
    let mut cached_v =
        BestSourceProvider::open_cached_only(&clip, &bs_opts).expect("cached mp4 video");
    assert_eq!(cached_v.info().num_frames, expected_num_frames);
    assert_eq!(cached_v.info().keyframes, expected_keyframes);
    let mut got_rgba = Vec::new();
    assert_eq!(
        cached_v
            .decode_frame_into(75, &mut got_rgba)
            .expect("cached frame 75"),
        expected_pts
    );
    assert_eq!(got_rgba, expected_rgba);

    let cached_a = BestSourceAudio::open_cached_only(&clip, &bs_opts).expect("cached mp4 audio");
    assert_eq!(cached_a.audio_info().num_samples, expected_samples);
}

#[test]
fn quick_video_d3d11_strictly_increasing_seeks_and_non_monotonic_fallback() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("quick-d3d11-strict-pts");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let path = dir.join("gop48.mkv");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x120:rate=25",
        "-frames:v",
        "160",
        "-c:v",
        "libopenh264",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "48",
        path.to_str().expect("fixture path"),
    ]);

    let bs = open_bs(&path);
    let map = bs.time_map().expect("bs time_map").clone();
    let raw_pts = bs.info().frame_pts_ms.clone();

    let mut quick = QuickVideo::open(&path, -1, 0).expect("quick open");
    assert!(
        quick
            .apply_packet_map(map.clone(), &raw_pts, (1, 1000))
            .expect("apply strictly increasing packet map")
    );

    // Frame 0 may return a software PrepareFallbackDisplayFrame on GPU-less runners; probe frame 1
    // first so headless hosts without D3D11VA return cleanly before running D3D11VA seek checks.
    let f1 = match quick.decode_d3d11(1) {
        Ok(Some(frame)) => frame,
        Ok(None) => return,
        Err(e) if e.is_permanent_hardware_error() => return,
        Err(e) => panic!("D3D11VA probe frame 1 failed unexpectedly: {e}"),
    };
    assert_eq!((f1.width, f1.height, f1.pts_ms), (160, 120, raw_pts[1]));

    if let Ok(Some(f0)) = quick.decode_d3d11(0) {
        assert_eq!((f0.width, f0.height, f0.pts_ms), (160, 120, raw_pts[0]));
        // Cold GOP seeks + short-forward catchups (>=10 frames SkipNonRefD3D11 & <10 frames SkipFrames).
        for &target in &[150, 43, 55, 60, 61, 136, 0, 96, 110] {
            let disp = quick
                .decode_d3d11(target)
                .expect("D3D11VA strict-PTS seek")
                .expect("exact D3D11VA display frame");
            assert_eq!(
                (disp.width, disp.height, disp.pts_ms),
                (160, 120, raw_pts[target]),
                "d3d11 strict seek frame {target}"
            );
        }

        // Flip StrictlyIncreasing off via duplicate PTS on an unvisited trailing frame, then seek safely.
        let mut non_mono_pts = raw_pts.clone();
        non_mono_pts[159] = non_mono_pts[158];
        assert!(
            quick
                .apply_packet_map(map, &non_mono_pts, (1, 1000))
                .expect("apply non-monotonic packet map")
        );
        for &target in &[136, 43, 55, 96] {
            let disp = quick
                .decode_d3d11(target)
                .expect("D3D11VA fallback seek")
                .expect("exact D3D11VA display frame on non-monotonic fallback");
            assert_eq!(
                (disp.width, disp.height, disp.pts_ms),
                (160, 120, raw_pts[target]),
                "d3d11 fallback seek frame {target}"
            );
        }
    }
}

#[test]
fn mpeg2_open_gop_d3d11_and_sw_seeks_match_sequential() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("mpeg2-open-gop");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let path = dir.join("interlaced.mkv");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x120:rate=30",
        "-frames:v",
        "90",
        "-c:v",
        "mpeg2video",
        "-flags",
        "+ilme+ildct",
        "-g",
        "15",
        "-bf",
        "2",
        "-pix_fmt",
        "yuv420p",
        path.to_str().expect("fixture path"),
    ]);

    let cache_dir = dir.join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let opts = BestSourceOptions {
        cache: IndexCache::Dir(cache_dir),
        ..BestSourceOptions::default()
    };
    let mut seq =
        BestSourceProvider::open_with_progress(&path, &opts, &AtomicBool::new(false), |_, _| {})
            .expect("initial mpeg2 open");
    let total = seq.info().num_frames;
    assert_eq!(total, 90);
    let mut rgba = Vec::new();
    let mut ref_frames = Vec::with_capacity(total);
    for frame in 0..total {
        let pts = seq
            .decode_frame_into(frame, &mut rgba)
            .expect("sequential mpeg2 frame");
        ref_frames.push((pts, checksum(&rgba)));
    }
    drop(seq);

    let mut seek = BestSourceProvider::open_cached_only(&path, &opts).expect("open cached mpeg2");
    for &target in &[0, 14, 15, 30, 43, 60, 75, 29, 44] {
        let pts = seek
            .decode_frame_into(target, &mut rgba)
            .expect("software mpeg2 seek");
        assert_eq!(
            (pts, checksum(&rgba)),
            ref_frames[target],
            "sw mpeg2 frame {target}"
        );
    }

    if let Ok(d0) = seek.decode_d3d11(0) {
        assert_eq!(d0.pts_ms, ref_frames[0].0);
        for &target in &[14, 15, 30, 43, 60, 75, 43, 14] {
            let disp = seek.decode_d3d11(target).expect("D3D11VA mpeg2 seek");
            assert_eq!(
                (disp.width, disp.height, disp.pts_ms),
                (160, 120, ref_frames[target].0),
                "d3d11 mpeg2 frame {target}"
            );
        }
    }
}

fn measure_pcm_ch0_hz(raw: &[u8], info: &media::AudioInfo) -> f64 {
    let f32_samples = interleaved_bytes_to_f32(raw, info);
    let ch = usize::try_from(info.channels).expect("channels").max(1);
    let mut up_crossings = 0usize;
    let mut prev = 0.0f32;
    let mut frames_counted = 0usize;
    for (idx, chunk) in f32_samples.chunks_exact(ch).enumerate() {
        let cur = chunk[0];
        if idx > 0 && prev <= 0.0 && cur > 0.0 {
            up_crossings += 1;
        }
        prev = cur;
        frames_counted += 1;
    }
    let dur_s = frames_counted as f64 / f64::from(info.sample_rate.max(1));
    if dur_s > 0.0 {
        up_crossings as f64 / dur_s
    } else {
        0.0
    }
}

fn build_multi_audio_clip(clip: &Path) {
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:r=24:d=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=220:sample_rate=48000:duration=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=660:sample_rate=48000:duration=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1320:sample_rate=44100:duration=3",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-map",
        "3:a",
        "-c:v",
        "libopenh264",
        "-c:a:0",
        "aac",
        "-ac:a:0",
        "2",
        "-c:a:1",
        "libopus",
        "-ac:a:1",
        "2",
        "-c:a:2",
        "aac",
        "-ac:a:2",
        "2",
        "-metadata:s:a:0",
        "language=jpn",
        "-metadata:s:a:0",
        "title=Dialogue 2.0",
        "-metadata:s:a:1",
        "language=eng",
        "-metadata:s:a:1",
        "title=Commentary",
        "-metadata:s:a:2",
        "language=und",
        "-metadata:s:a:2",
        "title=Instrumental",
        "-disposition:a:0",
        "default",
        clip.to_str().expect("clip path"),
    ]);
}

#[test]
fn list_audio_tracks_and_open_track_select_distinct_streams_sequential_and_seek() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("multi-audio-tracks");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let clip = dir.join("multi.mkv");
    build_multi_audio_clip(&clip);

    let tracks = media::list_audio_tracks(&clip).expect("list audio tracks");
    assert_eq!(tracks.len(), 3, "expected 3 audio streams in MKV");
    assert_eq!(tracks[0].language, "jpn");
    assert_eq!(tracks[0].title, "Dialogue 2.0");
    assert!(tracks[0].is_default);
    assert_eq!(tracks[0].codec, "aac");
    assert_eq!(tracks[0].sample_rate, 48_000);
    assert_eq!(tracks[1].language, "eng");
    assert_eq!(tracks[1].title, "Commentary");
    assert_eq!(tracks[1].codec, "opus");
    assert_eq!(tracks[1].sample_rate, 48_000);
    assert_eq!(tracks[2].title, "Instrumental");
    assert_eq!(tracks[2].codec, "aac");
    assert_eq!(tracks[2].sample_rate, 44_100);
    assert!(
        tracks[0]
            .display_label(1)
            .starts_with("#1: Dialogue 2.0 [jpn]")
    );

    let expected_hz = [220.0_f64, 660.0_f64, 1_320.0_f64];
    for (idx, (desc, want_hz)) in tracks.iter().zip(expected_hz.iter()).enumerate() {
        let mut stream =
            media::StreamingAudio::open_track(&clip, desc.stream_index).expect("open track");
        let info = stream.info().clone();
        assert_eq!(info.track, desc.stream_index, "resolved track index #{idx}");

        let half_sec = usize::try_from(info.sample_rate / 2).expect("half sec");
        let mut raw = Vec::new();
        // Skip first 4,096 frames so codec priming ramps do not skew frequency measurement.
        let _ = stream.read(4_096, &mut raw).expect("warm read");
        let got = stream.read(half_sec, &mut raw).expect("seq read");
        assert!(got > half_sec / 2);
        let seq_hz = measure_pcm_ch0_hz(&raw, &info);
        assert!(
            (seq_hz - want_hz).abs() < 35.0,
            "track #{idx} sequential hz {seq_hz} != expected {want_hz}"
        );

        // Seek to ~1.5 s and confirm distinct frequency holds across seek.
        let target = u64::from(info.sample_rate) * 3 / 2;
        stream.seek(target).expect("track seek");
        let got_seek = stream.read(half_sec, &mut raw).expect("seek read");
        assert!(got_seek > half_sec / 2);
        let seek_hz = measure_pcm_ch0_hz(&raw, &info);
        assert!(
            (seek_hz - want_hz).abs() < 35.0,
            "track #{idx} seek hz {seek_hz} != expected {want_hz}"
        );
    }

    assert!(media::StreamingAudio::open_track(&clip, 99).is_err());
}

fn build_spliced_mp3_avi(dir: &Path) -> PathBuf {
    let part1 = dir.join("part1.mp3");
    let part2 = dir.join("part2.mp3");
    let part3 = dir.join("part3.mp3");
    let combined = dir.join("combined.mp3");
    let avi = dir.join("spliced_mp3.avi");

    for (out_path, freq, sr, ch, br, dur) in [
        (&part1, "440", "44100", "2", "128k", "1.0"),
        (&part2, "880", "22050", "1", "64k", "0.4"),
        (&part3, "440", "44100", "2", "128k", "1.0"),
    ] {
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={freq}:sample_rate={sr}:duration={dur}"),
            "-c:a",
            "libmp3lame",
            "-ar",
            sr,
            "-ac",
            ch,
            "-b:a",
            br,
            "-write_xing",
            "0",
            "-id3v2_version",
            "0",
            out_path.to_str().expect("mp3 segment path"),
        ]);
    }

    let mut raw_mp3 = std::fs::read(&part1).expect("read part1");
    raw_mp3.extend_from_slice(&std::fs::read(&part2).expect("read part2"));
    // Append invalid/corrupt bytes around an MP3 syncword between mismatched segments.
    raw_mp3.extend_from_slice(&[0xFF, 0xFB, 0xFF, 0xFF, 0x00, 0x11, 0x22, 0x33]);
    raw_mp3.extend_from_slice(&std::fs::read(&part3).expect("read part3"));
    std::fs::write(&combined, &raw_mp3).expect("write combined mp3");

    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:r=25:d=2.4",
        "-i",
        combined.to_str().expect("combined mp3 path"),
        "-c:v",
        "libopenh264",
        "-c:a",
        "copy",
        avi.to_str().expect("avi path"),
    ]);
    avi
}

#[test]
fn streaming_audio_skips_mismatched_and_corrupt_mp3_frames_through_eof_and_seek() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("corrupt-mp3-avi");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let avi = build_spliced_mp3_avi(&dir);

    let mut stream = media::StreamingAudio::open_track(&avi, -1).expect("open spliced mp3 avi");
    let info = stream.info().clone();
    assert_eq!(info.sample_rate, 44_100);
    assert_eq!(info.channels, 2);

    let mut buf = Vec::new();
    let mut total_read = 0usize;
    loop {
        let got = stream
            .read(8_192, &mut buf)
            .expect("streaming read across mismatched/corrupt MP3 must never error");
        if got == 0 {
            break;
        }
        total_read += got;
    }
    assert!(
        total_read > 65_000,
        "expected > 1.4s of valid 44.1 kHz stereo PCM through mismatched splice to EOF, got {total_read}"
    );

    // Seeking across the mismatched segment (near 1.1s, 1.6s, and back to 0.2s) succeeds cleanly.
    for &target_frame in &[48_500u64, 70_000, 8_820, 44_100] {
        stream
            .seek(target_frame)
            .expect("seek across mismatched MP3 frame must not error");
        let _ = stream
            .read(4_096, &mut buf)
            .expect("read after seek across mismatched MP3 frame must not error");
    }
}

#[test]
fn list_video_tracks_discovers_multi_track_and_skips_attached_pic() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("multi-video-tracks");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let mkv = dir.join("multi.mkv");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=64x48:r=24:d=0.25",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=96x64:r=24:d=0.25",
        "-map",
        "0:v:0",
        "-map",
        "1:v:0",
        "-c:v:0",
        "libopenh264",
        "-c:v:1",
        "libopenh264",
        "-disposition:v:0",
        "default",
        "-disposition:v:1",
        "forced",
        "-metadata:s:v:0",
        "language=jpn",
        "-metadata:s:v:0",
        "title=Main",
        "-metadata:s:v:1",
        "language=eng",
        "-metadata:s:v:1",
        "title=Angle2",
        mkv.to_str().expect("mkv path"),
    ]);

    let tracks = list_video_tracks(&mkv).expect("list_video_tracks mkv");
    assert_eq!(tracks.len(), 2, "expected 2 video tracks: {tracks:?}");
    assert_eq!((tracks[0].width, tracks[0].height), (64, 48));
    assert_eq!((tracks[1].width, tracks[1].height), (96, 64));
    assert!(tracks[0].is_default);
    assert!(!tracks[1].is_default);
    assert!(tracks[1].is_forced);
    assert_eq!(tracks[0].language, "jpn");
    assert_eq!(tracks[1].language, "eng");
    assert_eq!(tracks[0].title, "Main");
    assert_eq!(tracks[1].title, "Angle2");
    assert!(tracks[0].display_label(1).contains("Main [jpn]"));

    let opts = BestSourceOptions {
        cache: IndexCache::Disabled,
        threads: 1,
        ..BestSourceOptions::default()
    };
    let bs0 = BestSourceProvider::open_track(&mkv, tracks[0].stream_index, &opts)
        .expect("open video track 0");
    let bs1 = BestSourceProvider::open_track(&mkv, tracks[1].stream_index, &opts)
        .expect("open video track 1");
    assert_eq!((bs0.info().width, bs0.info().height), (64, 48));
    assert_eq!((bs1.info().width, bs1.info().height), (96, 64));

    let q1 = QuickVideo::open_track(&mkv, tracks[1].stream_index, 1).expect("quick track 1");
    assert_eq!((q1.info().width, q1.info().height), (96, 64));

    // Embedded MJPEG cover art marked attached_pic must be filtered out of track list.
    let mp4_pic = dir.join("with_cover.mp4");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=64x48:r=24:d=0.25",
        "-f",
        "lavfi",
        "-i",
        "color=c=green:s=32x32:r=1:d=1",
        "-map",
        "0:v:0",
        "-map",
        "1:v:0",
        "-frames:v:1",
        "1",
        "-c:v:0",
        "libopenh264",
        "-c:v:1",
        "mjpeg",
        "-disposition:v:0",
        "default",
        "-disposition:v:1",
        "attached_pic",
        mp4_pic.to_str().expect("mp4 pic path"),
    ]);
    let pic_tracks = list_video_tracks(&mp4_pic).expect("list_video_tracks with attached_pic");
    assert_eq!(
        pic_tracks.len(),
        1,
        "attached_pic stream must be skipped: {pic_tracks:?}"
    );
    assert_eq!((pic_tracks[0].width, pic_tracks[0].height), (64, 48));
}

#[test]
fn display_matrix_rotation_normalized_across_track_list_and_providers() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("rotation-matrix");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let base = dir.join("base.mp4");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=48x32:r=24:d=0.2",
        "-c:v",
        "libopenh264",
        base.to_str().expect("base mp4 path"),
    ]);
    let opts = BestSourceOptions {
        cache: IndexCache::Disabled,
        threads: 1,
        ..BestSourceOptions::default()
    };

    for (cli_rot, expected_cw) in [("-90", 90), ("180", 180), ("90", 270)] {
        let path = dir.join(format!("rot-{expected_cw}.mp4"));
        run_ffmpeg(&[
            "-display_rotation:v:0",
            cli_rot,
            "-i",
            base.to_str().expect("base path"),
            "-c",
            "copy",
            path.to_str().expect("rotated mp4 path"),
        ]);
        let tracks = list_video_tracks(&path).expect("list rotated tracks");
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].rotation_deg, expected_cw,
            "track rotation for display_rotation={cli_rot}"
        );

        let mut bs = BestSourceProvider::open(&path, &opts).expect("open rotated bs");
        assert_eq!(bs.stream_metadata().rotation_deg, expected_cw);
        let mut planar = PlanarFrame::default();
        bs.decode_planar_into(0, &mut planar).expect("planar 0");
        assert_eq!(planar.props.rotation_deg, expected_cw);
        assert_eq!(bs.last_frame_props().rotation_deg, expected_cw);

        let quick = QuickVideo::open(&path, -1, 1).expect("open rotated quick");
        assert_eq!(quick.stream_metadata().rotation_deg, expected_cw);
        assert_eq!(quick.last_frame_props().rotation_deg, expected_cw);
    }
}

#[test]
fn hdr_pq_and_hlg_metadata_and_software_lut_tonemap_fallback() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("hdr-lut-fallback");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let opts = BestSourceOptions {
        cache: IndexCache::Disabled,
        threads: 1,
        ..BestSourceOptions::default()
    };

    for (name, trc, expected_trc) in [
        ("pq", "smpte2084", bestsource_sys::AVCOL_TRC_SMPTE2084),
        (
            "hlg",
            "arib-std-b67",
            bestsource_sys::AVCOL_TRC_ARIB_STD_B67,
        ),
    ] {
        let path = dir.join(format!("{name}.mkv"));
        let vf = format!(
            "format=yuv420p10le,setparams=colorspace=bt2020nc:color_primaries=bt2020:color_trc={trc}:range=tv"
        );
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x32:r=24:d=0.2",
            "-vf",
            &vf,
            "-c:v",
            "ffv1",
            "-colorspace",
            "bt2020nc",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            trc,
            "-color_range",
            "tv",
            path.to_str().expect("hdr path"),
        ]);

        let mut bs = BestSourceProvider::open(&path, &opts).expect("open hdr bs");
        let meta = bs.stream_metadata();
        assert_eq!(meta.colorspace, bestsource_sys::AVCOL_SPC_BT2020_NCL);
        assert_eq!(meta.primaries, bestsource_sys::AVCOL_PRI_BT2020);
        assert_eq!(meta.transfer, expected_trc);
        assert!(meta.is_hdr());

        let mut raw_rgba = Vec::new();
        let mut tm_rgba = Vec::new();
        bs.decode_frame_into(0, &mut raw_rgba)
            .expect("raw decode frame");
        bs.decode_frame_rgba_with_options(0, &mut tm_rgba, true)
            .expect("tone-mapped decode frame");
        assert_eq!(raw_rgba.len(), 64 * 32 * 4);
        assert_eq!(tm_rgba.len(), 64 * 32 * 4);
        assert_ne!(
            raw_rgba, tm_rgba,
            "{name} CPU HDR LUT tone-mapping must alter HDR signal into SDR sRGB"
        );
        assert!(bs.last_frame_props().is_hdr());

        let mut quick = QuickVideo::open(&path, -1, 1).expect("open hdr quick");
        assert_eq!(quick.stream_metadata().transfer, expected_trc);
        let mut q_tm = Vec::new();
        quick
            .decode_frame_rgba_with_options(0, &mut q_tm, true)
            .expect("quick tone-mapped");
        assert_eq!(q_tm.len(), 64 * 32 * 4);
        // The tracker's lazy reader and raw snapshots are SDR RGBA8 surfaces,
        // just like the software preview, even when a native scRGB overlay is active.
        let mut source = media::CachedRgbaSource::new(path.clone(), None, -1, 64, 32, 4);
        let mut snapshot = Vec::new();
        assert!(source.read_rgba_frame(0, &mut snapshot));
        assert!(
            snapshot == q_tm,
            "{name} lazy snapshot must use the HDR LUT"
        );
        assert!(
            snapshot != raw_rgba,
            "{name} snapshot still has the encoded HDR signal"
        );
    }
}

#[test]
fn interlaced_tff_and_bff_flags_detected_by_providers() {
    if ffmpeg().is_none() {
        return;
    }
    let dir = work_dir().join("interlace-detect");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let opts = BestSourceOptions {
        cache: IndexCache::Disabled,
        threads: 1,
        ..BestSourceOptions::default()
    };

    for (field_mode, expect_tff) in [("tff", true), ("bff", false)] {
        let path = dir.join(format!("interlaced-{field_mode}.mkv"));
        let vf = format!("setfield={field_mode},format=yuv420p");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=25:d=0.25",
            "-vf",
            &vf,
            "-c:v",
            "mpeg2video",
            "-flags",
            "+ildct+ilme",
            "-alternate_scan",
            "1",
            "-b:v",
            "800k",
            path.to_str().expect("interlaced path"),
        ]);

        let mut bs = BestSourceProvider::open(&path, &opts).expect("open interlaced bs");
        let mut rgba = Vec::new();
        bs.decode_frame_into(0, &mut rgba)
            .expect("decode interlaced");
        let fprops = bs.last_frame_props();
        assert!(
            fprops.interlaced_frame,
            "mpeg2video +ildct must report interlaced_frame=true ({field_mode})"
        );
        assert_eq!(
            fprops.top_field_first, expect_tff,
            "top_field_first mismatch for setfield={field_mode}"
        );

        let quick = QuickVideo::open(&path, -1, 1).expect("open interlaced quick");
        let qprops = quick.last_frame_props();
        assert!(qprops.interlaced_frame);
        assert_eq!(qprops.top_field_first, expect_tff);
    }
}
