//! Integration tests for Wave 9 `app-native` wiring:
//! - Multi-video track discovery & `open_video_track` + async `MediaEvent::VideoTracks`
//! - Display Matrix rotation metadata -> `NativeVideo::display_rotation_deg()` + `MediaEvent::VideoDisplayRotation`
//! - `ConfiguredDummyVideoProvider` + `LibassRenderer` compositing
//! - `NativeFileDialogs` Wave 9 `PickKind::Video` / `PickKind::Audio` format coverage
//! - Live `HdrDisplayMode` / `DeinterlaceMode` setters and headless `sync_hdr_surface` safety

#![allow(clippy::expect_used, clippy::unwrap_used)]

use app_core::media::{ConfiguredDummyVideoProvider, MediaEvent, MediaFactory, VideoProvider};
use app_native::{NativeFactory, NativeFileDialogs, native_editor};
use ass_core::{AssEvent, AssTime, ScriptFile};
use std::path::{Path, PathBuf};
use std::process::Command;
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
