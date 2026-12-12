//! Integration tests for Wave 9 `app-native` wiring:
//! - Multi-video track discovery & `open_video_track` + async `MediaEvent::VideoTracks`
//! - Display Matrix rotation metadata -> `NativeVideo::display_rotation_deg()` + `MediaEvent::VideoDisplayRotation`
//! - `ConfiguredDummyVideoProvider` + `LibassRenderer` compositing
//! - `NativeFileDialogs` Wave 9 `PickKind::Video` / `PickKind::Audio` format coverage
//! - Live `HdrDisplayMode` / `DeinterlaceMode` setters and headless `sync_hdr_surface` safety

#![allow(clippy::expect_used, clippy::unwrap_used)]

use app_core::media::{
    AudioProvider as _, ConfiguredDummyVideoProvider, MediaEvent, MediaFactory, VideoProvider,
};
use app_native::{
    NativeAudio, NativeFactory, NativeFileDialogs, native_editor, probe_audio_tracks,
};
use ass_core::{AssEvent, AssTime, ScriptFile};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use ui_dialogs_extra::DummyVideoConfig;

fn find_ffmpeg() -> Option<PathBuf> {
    let found = find_ffmpeg_inner();
    assert!(
        found.is_some()
            || (std::env::var_os("HLOUIS_NATIVE_DIR").is_none()
                && std::env::var_os("CI").is_none()),
        "ffmpeg must be present when HLOUIS_NATIVE_DIR or CI is set"
    );
    found
}

fn find_ffmpeg_inner() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HLOUIS_FFMPEG") {
        let exe = PathBuf::from(p);
        if exe.is_file() {
            return Some(exe);
        }
    }
    if let Ok(native_dir) = std::env::var("HLOUIS_NATIVE_DIR") {
        for rel in [
            "tools/ffmpeg.exe",
            "tools/ffmpeg",
            "bin/ffmpeg.exe",
            "bin/ffmpeg",
        ] {
            let exe = Path::new(&native_dir).join(rel);
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    let fallback_tools =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native/tools/ffmpeg.exe");
    if fallback_tools.is_file() {
        return Some(fallback_tools);
    }
    if let Ok(out) = Command::new("ffmpeg").arg("-version").output()
        && out.status.success()
    {
        return Some(PathBuf::from("ffmpeg"));
    }
    None
}

fn poll_until(
    provider: &mut dyn VideoProvider,
    timeout: Duration,
    mut on_events: impl FnMut(&[MediaEvent]) -> bool,
) -> bool {
    let start = Instant::now();
    let mut events = Vec::new();
    while start.elapsed() < timeout {
        events.clear();
        provider.poll(&mut events);
        if !events.is_empty() && on_events(&events) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    false
}

#[test]
fn native_factory_lists_and_opens_multiple_video_tracks_and_emits_async_events() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("two_tracks.mkv");
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=64x48:r=24:d=0.5",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=96x64:r=24:d=0.5",
            "-map",
            "0:v",
            "-map",
            "1:v",
            "-c:v:0",
            "libopenh264",
            "-c:v:1",
            "libopenh264",
            "-metadata:s:v:0",
            "title=Main",
            "-metadata:s:v:1",
            "title=Clean",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg two video tracks");
    assert!(status.success());

    let mut factory = NativeFactory::new();
    assert!(factory.populates_video_tracks_async());
    let tracks = factory.list_video_tracks(&path).expect("list_video_tracks");
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].width, 64);
    assert_eq!(tracks[1].width, 96);

    let ctx = egui::Context::default();
    let mut vid1 = factory
        .open_video_track(&path, tracks[1].stream_index, &ctx, String::new())
        .expect("open track 1");

    let mut saw_tracks = false;
    let mut ready_width = 0u32;
    let mut active_idx = None;
    let ok = poll_until(&mut *vid1, Duration::from_secs(20), |evts| {
        for e in evts {
            match e {
                MediaEvent::VideoReady(meta) => ready_width = meta.width,
                MediaEvent::VideoTracks {
                    entries,
                    active_stream_index,
                } => {
                    saw_tracks = entries.len() == 2;
                    active_idx = *active_stream_index;
                }
                _ => {}
            }
        }
        saw_tracks && ready_width > 0
    });
    assert!(ok, "timed out waiting for VideoReady + VideoTracks");
    assert_eq!(ready_width, 96);
    assert_eq!(active_idx, Some(tracks[1].stream_index));

    // B-09: scene detection source for track 1 must read track 1 (96x64), not default track 0 (64x48).
    let mut scene_src = vid1.scene_detect_source().expect("scene detect source");
    assert_eq!((scene_src.width(), scene_src.height()), (96, 64));
    let mut luma = Vec::new();
    assert!(
        scene_src.read_luma_frame(0, &mut luma),
        "B-09: CachedLumaSource failed reading selected track 1"
    );
    assert_eq!(luma.len(), 96 * 64);

    // Verify HDR/Deinterlace setters and headless sync_hdr_surface execute safely without panicking.
    vid1.set_hdr_display_mode(settings::HdrDisplayMode::ToneMapSdr);
    vid1.set_deinterlace_mode(settings::DeinterlaceMode::TopFieldFirst);
    vid1.sync_hdr_surface(
        0,
        None,
        [0.0, 0.0, 1.0, 1.0],
        0,
        true,
        settings::HdrDisplayMode::ToneMapSdr,
    );
}

#[test]
fn native_video_surfaces_display_matrix_rotation_from_container() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let dir = TempDir::new().expect("tempdir");
    let base = dir.path().join("base.mp4");
    let rot_path = dir.path().join("rotated_90.mp4");
    let ok1 = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=48x32:r=24:d=0.3",
            "-c:v",
            "libopenh264",
        ])
        .arg(&base)
        .status()
        .expect("ffmpeg base mp4")
        .success();
    assert!(ok1);

    let ok2 = Command::new(&ffmpeg)
        .args(["-y", "-v", "error", "-display_rotation:v:0", "-90", "-i"])
        .arg(&base)
        .args(["-c", "copy"])
        .arg(&rot_path)
        .status()
        .expect("ffmpeg rotated mp4")
        .success();
    assert!(ok2);

    let mut factory = NativeFactory::new();
    let ctx = egui::Context::default();
    let mut vid = factory
        .open_video(&rot_path, &ctx, String::new())
        .expect("open rotated video");

    let mut saw_rotation = None;
    let got = poll_until(&mut *vid, Duration::from_secs(20), |evts| {
        for e in evts {
            if let MediaEvent::VideoDisplayRotation(deg) = e {
                saw_rotation = Some(*deg);
            }
        }
        saw_rotation.is_some()
    });
    assert!(got, "timed out waiting for VideoDisplayRotation");
    assert_eq!(saw_rotation, Some(90));
    assert_eq!(vid.display_rotation_deg(), 90);
}

#[test]
fn configured_dummy_video_composites_subtitles_with_libass_renderer() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(500),
            "{\\an5\\fs48\\c&H00FFFFFF&}Dummy Subtitle".to_owned(),
        ));
    let (app, problems) = native_editor(script.clone());
    assert!(
        problems.is_empty(),
        "unexpected init warnings: {problems:?}"
    );

    let cfg = DummyVideoConfig {
        width: 160,
        height: 90,
        frame_count: 10,
        fps: 24.0,
        color_rgb: [0, 0, 0],
        checkerboard: false,
    };
    let mut prov = ConfiguredDummyVideoProvider::new(cfg);
    assert!(prov.needs_host_subtitle_compositing());
    prov.request_frame(0);
    prov.composite_subtitles_with(0, &script, &*app.renderer);
    let pixels = prov.frame_rgba(0).expect("dummy RGBA frame");
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[0] > 30 || px[1] > 30 || px[2] > 30),
        "LibassRenderer must render visible white subtitle glyphs onto solid black dummy video"
    );
}

#[test]
fn native_file_dialogs_cover_all_wave9_video_and_audio_extensions() {
    let video_exts = NativeFileDialogs::video_filter_extensions();
    for required in [
        "mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "mts", "m2t", "wmv", "flv", "ogv",
        "mpg", "mpeg", "vob", "rmvb", "rm", "mxf", "3gp", "3g2", "f4v", "asf", "divx", "ivf",
        "y4m", "nut", "dv", "264", "h264", "265", "hevc", "av1", "obu",
    ] {
        assert!(
            video_exts.contains(&required),
            "PickKind::Video filter missing extension `{required}`"
        );
    }

    let audio_exts = NativeFileDialogs::audio_filter_extensions();
    for required in [
        "wav", "flac", "mp3", "mp2", "mpa", "aac", "m4a", "ogg", "oga", "opus", "mka", "ac3",
        "eac3", "dts", "dtshd", "thd", "truehd", "mlp", "wma", "aif", "aiff", "ape", "wv", "tta",
        "amr", "caf", "w64",
    ] {
        assert!(
            audio_exts.contains(&required),
            "PickKind::Audio filter missing extension `{required}`"
        );
    }
}

#[test]
fn b06_software_predecode_first_frame_deinterlaces_interlaced_tff() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("interlaced_tff.mkv");
    let ok = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x32:r=24:d=0.5",
            "-vf",
            "format=yuv420p,geq=lum='if(eq(mod(Y\\,2)\\,0)\\,220\\,16)':cb=128:cr=128,setparams=field_mode=tff",
            "-c:v",
            "ffv1",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg interlaced ffv1")
        .success();
    assert!(ok);

    let mut factory = NativeFactory::new();
    let ctx = egui::Context::default();
    let mut vid = factory
        .open_video(&path, &ctx, String::new())
        .expect("open sw video");
    let start = Instant::now();
    let mut evts = Vec::new();
    let mut seen_evts = Vec::new();
    while vid.frame_rgba(0).is_none() {
        evts.clear();
        vid.poll(&mut evts);
        for e in &evts {
            seen_evts.push(format!("{e:?}"));
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out waiting for initial SW frame 0; events={seen_evts:?}"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
    let rgba = vid.frame_rgba(0).expect("frame 0 rgba");
    let row0_r = rgba[(32) * 4]; // y=0, x=32 (even kept field -> bright)
    let row3_r = rgba[(3 * 64 + 32) * 4]; // y=3, x=32 (odd interpolated field -> bright, not combed 0)
    assert!(row0_r > 180, "expected bright kept even row, got {row0_r}");
    assert!(
        row3_r > 140,
        "B-06: predecode_first_frame did not deinterlace SW frame 0 (odd row3_r={row3_r})"
    );
}

#[test]
fn w18_ui_03_probe_audio_tracks_header_only_and_handles_no_audio_mkv() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let dir = TempDir::new().expect("tempdir");
    let multi_path = dir.path().join("multi_audio.mkv");
    let ok_multi = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=32x32:r=24:d=0.3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=0.3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000:duration=0.3",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-c:v",
            "libopenh264",
            "-c:a",
            "pcm_s16le",
            "-disposition:a:0",
            "0",
            "-disposition:a:1",
            "default",
        ])
        .arg(&multi_path)
        .status()
        .expect("ffmpeg multi-audio mkv")
        .success();
    assert!(ok_multi);

    // Warm once so OS page cache is fair, then confirm fast header-only probe works on multi-track MKV.
    let tracks = probe_audio_tracks(&multi_path).expect("probe multi-audio mkv");
    assert_eq!(tracks.len(), 2);
    assert!(!tracks[0].is_default, "track 0 must have FlagDefault=0");
    assert!(tracks[1].is_default, "track 1 must have FlagDefault=1");

    let video_only = dir.path().join("video_only.mkv");
    let ok_vo = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=32x32:r=24:d=0.3",
            "-c:v",
            "libopenh264",
            "-an",
        ])
        .arg(&video_only)
        .status()
        .expect("ffmpeg video-only mkv")
        .success();
    assert!(ok_vo);

    let no_tracks = probe_audio_tracks(&video_only).expect("probe video-only mkv");
    assert_eq!(no_tracks, Vec::new());
}

#[test]
fn opus30_prepare_clip_reader_honors_mkv_flag_default_track_2_and_cancel() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("flag_default_track2.mkv");
    let ok = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=0.4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000:duration=0.4",
            "-map",
            "0:a",
            "-map",
            "1:a",
            "-c:a",
            "pcm_s16le",
            "-disposition:a:0",
            "0",
            "-disposition:a:1",
            "default",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg two-track default-2 mkv")
        .success();
    assert!(ok);

    let ctx = egui::Context::default();
    let mut audio = NativeAudio::open(&path, &ctx, None).expect("open default audio");
    let start = Instant::now();
    let mut evts = Vec::new();
    let mut ready = false;
    while start.elapsed() < Duration::from_secs(20) {
        evts.clear();
        audio.poll(&mut evts);
        if evts.iter().any(|e| {
            matches!(
                e,
                MediaEvent::AudioReady { .. } | MediaEvent::AudioTracks { .. }
            )
        }) && audio.resolved_source_track() >= 0
        {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        ready,
        "timed out waiting for NativeAudio FlagDefault track resolution"
    );
    let tracks = probe_audio_tracks(&path).expect("probe tracks");
    assert_eq!(tracks.len(), 2);
    assert_eq!(audio.resolved_source_track(), tracks[1].stream_index);

    // Pre-cancelled job_cancel flag must abort prepare_clip_reader_with_cancel cleanly.
    let cancelled = Arc::new(AtomicBool::new(true));
    let cancel_factory = audio
        .prepare_clip_reader_with_cancel(cancelled)
        .expect("clip factory");
    assert!(
        cancel_factory().is_err(),
        "pre-set job_cancel must abort opening clip reader"
    );

    // Uncancelled job exports Track #2 (880 Hz), NOT Track #1 (440 Hz).
    let active_cancel = Arc::new(AtomicBool::new(false));
    let factory = audio
        .prepare_clip_reader_with_cancel(active_cancel)
        .expect("clip factory");
    let mut reader = factory().expect("open resolved clip reader");
    reader.seek(0).expect("seek clip start");
    let mut raw = Vec::new();
    let got = reader.read_frames(9_600, &mut raw).expect("read PCM");
    assert!(got >= 4_800, "expected >= 100 ms of PCM, got {got} frames");
    let ch = usize::from(reader.spec().channels.max(1));
    let samples: Vec<i16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .step_by(ch)
        .take(got)
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    let rising_crossings = samples.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
    let est_hz = (rising_crossings as f64) * 48_000.0 / (samples.len() as f64);
    assert!(
        (est_hz - 880.0).abs() < 60.0,
        "exported clip must be Track #2 (~880 Hz), measured {est_hz:.1} Hz"
    );
}

// The app's "raw" frame reader removes subtitles, not HDR tone mapping.
// Get independent PQ and SDR references by controlling the decoder's LUT directly.
fn pq_and_sdr_references(path: &Path) -> (Vec<u8>, Vec<u8>) {
    let mut decoder = media::QuickVideo::open(path, -1, 1).expect("open PQ reference");
    let mut pq = Vec::new();
    decoder
        .decode_frame_rgba_with_options(0, &mut pq, false)
        .expect("decode untreated PQ");
    assert!(
        decoder.last_frame_props().is_hdr(),
        "fixture lost HDR metadata"
    );
    let mut sdr = Vec::new();
    decoder
        .decode_frame_rgba_with_options(0, &mut sdr, true)
        .expect("decode with HDR LUT");
    assert!(
        pq != sdr,
        "fixture must distinguish PQ from tone-mapped SDR"
    );
    (pq, sdr)
}

#[test]
fn opus49_sw_raw_snapshot_applies_deinterlace_and_hdr_tonemap() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let dir = TempDir::new().expect("tempdir");

    // 1) Interlaced TFF software raw snapshot must be deinterlaced off UI thread.
    let int_path = dir.path().join("interlaced_raw_snap.mkv");
    let ok_int = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x32:r=24:d=0.4",
            "-vf",
            "format=yuv420p,geq=lum='if(eq(mod(Y\\,2)\\,0)\\,220\\,16)':cb=128:cr=128,setparams=field_mode=tff",
            "-c:v",
            "ffv1",
        ])
        .arg(&int_path)
        .status()
        .expect("ffmpeg interlaced")
        .success();
    assert!(ok_int);

    let mut factory = NativeFactory::new();
    let ctx = egui::Context::default();
    let mut vid = factory
        .open_video(&int_path, &ctx, String::new())
        .expect("open sw interlaced");
    let start = Instant::now();
    let mut evts = Vec::new();
    while vid.frame_rgba(0).is_none() {
        evts.clear();
        vid.poll(&mut evts);
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(15));
    }
    let (rw, rh, raw_deint) = vid.capture_snapshot_rgba(0, true).expect("SW raw snapshot");
    assert_eq!((rw, rh), (64, 32));
    let row3_r = raw_deint[(3 * 64 + 32) * 4];
    assert!(
        row3_r > 140,
        "Opus #49: SW raw snapshot must preserve BWDIF deinterlacing (row3_r={row3_r})"
    );

    // 2) HDR10 PQ software raw snapshot must match tone-mapped SW output (not un-tonemapped PQ).
    let hdr_path = dir.path().join("hdr10_sw_raw_snap.mkv");
    let ok_hdr = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=#C04010:s=64x32:r=24:d=0.4",
            "-vf",
            "format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
            "-c:v",
            "ffv1",
        ])
        .arg(&hdr_path)
        .status()
        .expect("ffmpeg hdr10")
        .success();
    assert!(ok_hdr);

    let mut hdr_vid = factory
        .open_video(&hdr_path, &ctx, String::new())
        .expect("open sw hdr10");
    let start_hdr = Instant::now();
    while hdr_vid.frame_rgba(0).is_none() {
        evts.clear();
        hdr_vid.poll(&mut evts);
        assert!(start_hdr.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(15));
    }
    let display_hdr_rgba = hdr_vid.frame_rgba(0).expect("HDR SW frame 0").to_vec();
    let (hw, hh, raw_hdr_rgba) = hdr_vid
        .capture_snapshot_rgba(0, true)
        .expect("HDR SW raw snapshot");
    assert_eq!((hw, hh), (64, 32));
    assert_eq!(
        raw_hdr_rgba, display_hdr_rgba,
        "Opus #49: SW raw snapshot must apply identical HDR tone-mapping as SW preview"
    );
    let mut raw_src = hdr_vid.raw_frame_source().expect("raw_frame_source");
    let mut reader_rgba = Vec::new();
    assert!(raw_src.read_raw_rgba_frame(0, &mut reader_rgba));
    assert_eq!(
        reader_rgba, display_hdr_rgba,
        "T-14: lazy raw reader must match the tone-mapped SW preview"
    );
    let (untonemapped_rgba, mapped_rgba) = pq_and_sdr_references(&hdr_path);
    assert_eq!(
        raw_hdr_rgba, mapped_rgba,
        "Opus #49: SW raw snapshot must match the decoder's explicit HDR LUT"
    );
    assert_ne!(
        raw_hdr_rgba, untonemapped_rgba,
        "Opus #49: SW raw snapshot must NOT return un-tonemapped PQ bytes"
    );
}
